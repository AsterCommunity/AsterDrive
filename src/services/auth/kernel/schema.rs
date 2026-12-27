//! Minimal SeaORM views of Forge tables whose stores are crate-private, used only to verify the
//! schema before connecting Forge's stores. Forge owns the tables and their stores; Drive never
//! reads or writes these entities.
// Schema verification for the shared account kernel: Forge keeps these tables crate-private, so Drive maps only their columns for the one startup check.

use sea_orm::entity::prelude::*;

/// `aster_forge_external_auth_login_flows`, as Forge's migration creates it.
pub(super) mod login_flow {
    use super::*;

    /// A started sign-in row.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_login_flows")]
    pub struct Model {
        /// SHA-256 of the OAuth `state`.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(64))"
        )]
        pub state_hash: String,
        /// SHA-256 of the browser binding secret.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub browser_binding_hash: String,
        /// Drive provider row id.
        pub provider_id: i64,
        /// OIDC nonce.
        pub nonce: Option<String>,
        /// PKCE verifier.
        pub pkce_verifier: Option<String>,
        /// Redirect URI.
        pub redirect_uri: String,
        /// Return path after sign-in.
        pub return_path: String,
        /// Creation time.
        pub created_at: DateTimeUtc,
        /// Expiry time.
        pub expires_at: DateTimeUtc,
        /// Consumption time.
        pub consumed_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `aster_forge_external_auth_pending_flows`, as Forge's migration creates it.
pub(super) mod pending_flow {
    use super::*;

    /// A pending link or mail-step flow row.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_external_auth_pending_flows")]
    pub struct Model {
        /// SHA-256 of the pending flow's public token.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(64))"
        )]
        pub flow_hash: String,
        /// SHA-256 of the browser binding secret.
        #[sea_orm(column_type = "String(StringLen::N(64))")]
        pub browser_binding_hash: String,
        /// Drive provider row id.
        pub provider_id: i64,
        /// Identity namespace.
        pub identity_namespace: String,
        /// Provider subject.
        pub subject: String,
        /// Provider-reported email.
        pub provider_email: Option<String>,
        /// Provider display name.
        pub display_name: Option<String>,
        /// Provider preferred username.
        pub preferred_username: Option<String>,
        /// Return path after sign-in.
        pub return_path: String,
        /// Creation time.
        pub created_at: DateTimeUtc,
        /// Expiry time.
        pub expires_at: DateTimeUtc,
        /// Consumption time.
        pub consumed_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `aster_forge_auth_verification_tokens`, as Forge's migration creates it (the verification
/// token store is crate-private in Forge).
pub(super) mod verification_token {
    use sea_orm::entity::prelude::*;

    /// One verification token row.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "aster_forge_auth_verification_tokens")]
    pub struct Model {
        /// Encoded subject.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(191))"
        )]
        pub subject: String,
        /// Purpose reverse-DNS name.
        #[sea_orm(
            primary_key,
            auto_increment = false,
            column_type = "String(StringLen::N(128))"
        )]
        pub purpose: String,
        /// `link` or `code`.
        pub kind: String,
        /// Token hash.
        pub token_hash: String,
        /// Target payload.
        pub target: Option<String>,
        /// Binding payload.
        pub binding: Option<String>,
        /// Attempts left.
        pub attempts_left: i16,
        /// Issuance fence.
        pub issue_id: String,
        /// Issued time.
        pub issued_at: DateTimeUtc,
        /// Expiry time.
        pub expires_at: DateTimeUtc,
        /// Consumption time.
        pub consumed_at: Option<DateTimeUtc>,
    }

    /// No relations.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
