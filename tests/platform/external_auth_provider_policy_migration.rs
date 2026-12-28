//! Integration tests: the external-auth provider policy columns match Forge's `ProviderPolicy`.

use aster_drive_migration::{CurrentMigrator, MigratorTrait, SchemaManager};
use sea_orm::Database;

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn external_auth_provider_policy_columns_are_reshaped() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    CurrentMigrator::up(&db, None)
        .await
        .expect("full migrations should apply");
    let manager = SchemaManager::new(&db);
    for column in ["auto_link_verified_email_enabled", "require_email_verified"] {
        assert!(
            !manager
                .has_column("external_auth_providers", column)
                .await
                .unwrap(),
            "external_auth_providers.{column} should be dropped"
        );
    }
    for column in ["authoritative_domains", "trusted_tenant"] {
        assert!(
            manager
                .has_column("external_auth_providers", column)
                .await
                .unwrap(),
            "external_auth_providers.{column} should exist"
        );
    }
    assert!(
        manager
            .has_column("external_auth_providers", "auto_provision_enabled")
            .await
            .unwrap(),
        "auto_provision_enabled remains the provider account-creation switch"
    );

    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("the policy migration should roll back");
    for column in ["auto_link_verified_email_enabled", "require_email_verified"] {
        assert!(
            manager
                .has_column("external_auth_providers", column)
                .await
                .unwrap(),
            "rollback should restore external_auth_providers.{column}"
        );
    }
    for column in ["authoritative_domains", "trusted_tenant"] {
        assert!(
            !manager
                .has_column("external_auth_providers", column)
                .await
                .unwrap()
        );
    }
    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("the policy migration should reapply");
    assert!(
        manager
            .has_column("external_auth_providers", "trusted_tenant")
            .await
            .unwrap()
    );
}
