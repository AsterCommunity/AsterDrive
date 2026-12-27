use super::owner_info::{deserialize_resource_lock_owner_info, serialize_resource_lock_owner_info};
use super::*;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectOptions, ConnectionTrait, EntityTrait, Set, SqlxSqliteConnector,
};

use crate::config::{Config, DatabaseConfig, RuntimeConfig};
use crate::db::repository::{lock_namespace_repo, lock_repo, team_repo};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::mail::sender;
use crate::services::workspace::storage::WorkspaceResourceScope;
use crate::storage::{DriverRegistry, PolicySnapshot};
use crate::test_support::snapshot_dir_tree;
use aster_drive_model::entities::{
    file, file_blob, folder, resource_lock, storage_policy, team, user,
};
use aster_drive_model::types::{
    EntityType, LockDepth, LockMode, LockOrigin, LockRootKind, LockWorkspaceType,
    StoredLockOwnerInfo, UserRole, UserStatus,
};
use aster_forge_cache as cache;
use aster_forge_cache::{CacheBackend, CacheConfig, CacheExt, MemoryCache};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavLockAcquireResult, DavLockError, DavLockScope, DavLockSystem, DavResolve,
};
use aster_forge_webdav::ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId};
use aster_forge_webdav::testing::lock_acquire_request;
use aster_forge_webdav::wire::headers::DavTreeDepth;
use tokio::sync::Barrier;

struct ProjectionCacheSpy {
    inner: MemoryCache,
    get_calls: AtomicUsize,
    set_calls: AtomicUsize,
    fail_reads: bool,
}

impl ProjectionCacheSpy {
    fn new(fail_reads: bool) -> Self {
        Self {
            inner: MemoryCache::new(300, aster_forge_cache::CacheMetrics::disabled()),
            get_calls: AtomicUsize::new(0),
            set_calls: AtomicUsize::new(0),
            fail_reads,
        }
    }
}

#[async_trait]
impl CacheBackend for ProjectionCacheSpy {
    fn backend_name(&self) -> &'static str {
        "resource-lock-test"
    }

    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.inner.scope()
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        Ok(())
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
        if self.fail_reads {
            None
        } else {
            self.inner.get_bytes(key).await
        }
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.set_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }

    async fn check_gcra_support(
        &self,
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> std::result::Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_utils::time::TimeSource,
        fallback: aster_forge_cache::GcraFallback,
    ) -> std::result::Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
        self.inner.delete(key).await;
    }

    async fn delete_many(&self, keys: &[String]) {
        self.inner.delete_many(keys).await;
    }

    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }

    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }

    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.inner.delete_in_group(group, leaves).await;
    }

    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.inner.invalidate_group(group).await;
    }
}

fn webdav_credentials(user_id: i64) -> DavMutationCredentials {
    DavMutationCredentials::without_tokens(DavPrincipal::Authenticated(
        DavPrincipalId::new(user_id.to_string()).expect("user id is a principal id"),
    ))
}

async fn resolve_webdav_target(
    state: &PrimaryAppState,
    scope: crate::services::workspace::storage::WorkspaceStorageScope,
    path: &DavPath,
) -> crate::webdav::backend::DriveDavTarget {
    crate::webdav::backend::AsterDavFs::new_with_audit(
        state.clone(),
        None,
        scope,
        None,
        crate::services::ops::audit::AuditContext {
            user_id: scope.actor_user_id(),
            ip_address: None,
            user_agent: None,
        },
        state.config.webdav.payload_limit,
    )
    .resolve(path)
    .await
    .expect("WebDAV lock target should resolve")
}

fn webdav_lock_request<'a>(
    target: &'a crate::webdav::backend::DriveDavTarget,
    credentials: &'a DavMutationCredentials,
    timeout: std::time::Duration,
    scope: DavLockScope,
    depth: DavTreeDepth,
) -> aster_forge_webdav::ports::backend::DavLockAcquireRequest<
    'a,
    crate::webdav::backend::DriveDavTarget,
> {
    lock_acquire_request(target, None, timeout, scope, depth, credentials)
        .expect("authenticated credentials build a lock request")
}

struct LockTestFixture {
    state: PrimaryAppState,
    user: user::Model,
    team: team::Model,
    folder: folder::Model,
    file: file::Model,
    _temp_dir_guard: aster_forge_utils::raii::TempDirGuard,
}

fn sample_lock(owner_info: Option<StoredLockOwnerInfo>) -> resource_lock::Model {
    resource_lock::Model {
        id: 42,
        token: "urn:uuid:test".to_string(),
        namespace_id: 3,
        root_kind: LockRootKind::File,
        root_folder_id: None,
        root_file_id: Some(7),
        depth: LockDepth::Resource,
        mode: LockMode::Exclusive,
        origin: LockOrigin::Product,
        holder_user_id: Some(9),
        owner_info,
        timeout_at: None,
        lockroot_path: Some("/docs/report.txt".to_string()),
        created_at: Utc::now(),
    }
}

async fn build_lock_test_fixture() -> LockTestFixture {
    build_lock_test_fixture_with_pool_size(1).await
}

async fn build_lock_test_fixture_with_pool_size(pool_size: u32) -> LockTestFixture {
    let temp_root =
        std::env::temp_dir().join(format!("asterdrive-lock-service-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_root).expect("lock service temp root should exist");
    let temp_dir_guard = aster_forge_utils::raii::TempDirGuard::new(
        temp_root.clone(),
        "WebDAV lock service test temporary directory",
    );
    let database_url = if pool_size == 1 {
        "sqlite::memory:".to_string()
    } else {
        format!("sqlite://{}?mode=rwc", temp_root.join("locks.db").display())
    };

    let db = if pool_size == 1 {
        let db = crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: database_url.into(),
                pool_size,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("lock service test DB should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;
        db
    } else {
        let migration_db = crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: database_url.clone().into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("lock service migration DB should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(
            &migration_db,
        )
        .await;
        migration_db
            .close()
            .await
            .expect("lock service migration DB should close before the concurrency pool opens");

        let mut options = ConnectOptions::new(database_url);
        options
            .max_connections(pool_size)
            .min_connections(1)
            .sqlx_logging(false)
            .test_before_acquire(true)
            .map_sqlx_sqlite_pool_opts(|pool_options| {
                pool_options.after_connect(|connection, _metadata| {
                    Box::pin(async move {
                        use sea_orm::sqlx::Executor;

                        connection.execute("PRAGMA busy_timeout=15000;").await?;
                        connection.execute("PRAGMA synchronous=NORMAL;").await?;
                        connection.execute("PRAGMA foreign_keys=ON;").await?;
                        Ok(())
                    })
                })
            });
        let db = SqlxSqliteConnector::connect(options)
            .await
            .expect("multi-connection lock test DB should connect");
        db.execute_unprepared("PRAGMA journal_mode=WAL;")
            .await
            .expect("multi-connection lock test DB should enable WAL");

        let pool = db.get_sqlite_connection_pool();
        let first = pool
            .acquire()
            .await
            .expect("first SQLite writer connection should acquire");
        let second = pool
            .acquire()
            .await
            .expect("second SQLite writer connection should acquire");
        assert!(
            pool.size() >= 2,
            "concurrency tests require at least two live SQLite writer connections"
        );
        drop((first, second));
        db
    };

    let now = Utc::now();
    let mut policy = crate::storage::connectors::test_support::local_policy(
        temp_root.join("uploads").to_string_lossy().into_owned(),
    );
    policy.name = "Lock Test Policy".to_string();
    policy.is_default = true;
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(&db)
        .await
        .expect("lock test policy should insert");

    let user = user::ActiveModel {
        username: Set(format!("lock-user-{}", uuid::Uuid::new_v4())),
        email: Set(format!("lock-{}@example.com", uuid::Uuid::new_v4())),
        password_hash: Set("not-used".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock test user should insert");

    let team = team::ActiveModel {
        name: Set("Lock Test Team".to_string()),
        description: Set(String::new()),
        created_by: Set(user.id),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        archived_at: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock test team should insert");

    // 该 fixture 的 team workspace 代表真实已授权成员，不能再仅凭 created_by
    // 伪造访问资格；测试要验证锁/配额行为，而非绕过产品授权入口。
    aster_drive_model::entities::team_member::ActiveModel {
        team_id: Set(team.id),
        user_id: Set(user.id),
        role: Set(aster_drive_model::types::TeamMemberRole::Owner),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock fixture owner membership should insert");
    let folder = folder::ActiveModel {
        name: Set("docs".to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(user.id)),
        created_by_user_id: Set(Some(user.id)),
        created_by_username: Set(user.username.clone()),
        policy_id: Set(Some(policy.id)),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock test folder should insert");

    let blob = file_blob::ActiveModel {
        hash: Set(format!("lock-blob-{}", uuid::Uuid::new_v4())),
        size: Set(1),
        policy_id: Set(policy.id),
        storage_path: Set(Some(aster_drive_storage::object_path::new_blob_path())),
        thumbnail_path: Set(None),
        thumbnail_processor: Set(None),
        thumbnail_version: Set(None),
        ref_count: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock test blob should insert");

    let file = file::ActiveModel {
        name: Set("lock-target.txt".to_string()),
        folder_id: Set(Some(folder.id)),
        team_id: Set(None),
        blob_id: Set(blob.id),
        size: Set(1),
        owner_user_id: Set(Some(user.id)),
        created_by_user_id: Set(Some(user.id)),
        created_by_username: Set(user.username.clone()),
        mime_type: Set("text/plain".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("lock test file should insert");

    let runtime_config = Arc::new(RuntimeConfig::new());
    let cache = cache::create_cache(
        &CacheConfig::default(),
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("test memory cache should build");
    let mut config = Config::default();
    config.server.temp_dir = temp_root.join(".tmp").to_string_lossy().into_owned();
    config.server.upload_temp_dir = temp_root.join(".uploads").to_string_lossy().into_owned();
    let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
        crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );

    let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
    let outbox_dispatcher = forge_stores.mail_outbox(
        runtime_config.clone(),
        sender::runtime_sender(runtime_config.clone()),
    );
    let state = PrimaryAppState {
        audit_writer: forge_stores.audit_writer.clone(),
        clock: forge_stores.clock.clone(),
        audit_store: forge_stores.audit_store.clone(),
        account_store: forge_stores.account_store.clone(),
        audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
        system_config: forge_stores.system_config.clone(),
        runtime_lease_store: forge_stores.runtime_lease_store.clone(),
        scheduled_task_store: forge_stores.scheduled_task_store.clone(),
        mail_outbox_store: forge_stores.mail_outbox_store.clone(),
        db_handles: aster_forge_db::DbHandles::single(db),
        driver_registry: Arc::new(
            DriverRegistry::noop().expect("built-in storage connector registry"),
        ),
        runtime_config: runtime_config.clone(),
        policy_snapshot: Arc::new(PolicySnapshot::new()),
        config: Arc::new(config),
        cache,
        config_sync: crate::test_support::disabled_config_sync(),
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        mail_sender: sender::runtime_sender(runtime_config),
        storage_change_bus,
        storage_event_streams: Default::default(),
        remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
        mail_outbox: outbox_dispatcher,
        task_queue: forge_stores.task_queue.clone(),
    };

    LockTestFixture {
        state,
        user,
        team,
        folder,
        file,
        _temp_dir_guard: temp_dir_guard,
    }
}

async fn namespace_generation(
    fixture: &LockTestFixture,
    workspace_type: LockWorkspaceType,
    workspace_id: i64,
) -> i64 {
    lock_namespace_repo::find_by_workspace(fixture.state.writer_db(), workspace_type, workspace_id)
        .await
        .expect("namespace should query")
        .expect("namespace should exist")
        .generation
}

async fn projected_file_state(fixture: &LockTestFixture) -> ResourceLockState {
    let states = load_for_scope(
        &fixture.state,
        WorkspaceResourceScope::Personal {
            user_id: fixture.user.id,
        },
        std::slice::from_ref(&fixture.file),
        &[],
    )
    .await
    .expect("lock projection should load");
    state_for(&states, EntityType::File, fixture.file.id)
}

fn apply_webdav_lock_limit(fixture: &LockTestFixture, value: &str) {
    fixture
        .state
        .runtime_config
        .apply(aster_forge_config::system::SystemConfigEntry {
            id: 1,
            key: crate::config::definitions::WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY.to_string(),
            value: value.to_string(),
            value_type: aster_forge_config::system::ConfigValueType::Number,
            requires_restart: false,
            is_sensitive: false,
            source: aster_forge_config::system::ConfigSource::System,
            visibility: aster_forge_config::system::ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_WEBDAV.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        });
}

#[test]
fn serializes_and_deserializes_owner_payloads() {
    for owner_info in [
        ResourceLockOwnerInfo::Wopi(WopiLockOwnerInfo {
            app_key: "collabora".to_string(),
            lock: "lock-123".to_string(),
        }),
        ResourceLockOwnerInfo::Webdav(WebdavLockOwnerInfo {
            xml: "<D:owner xmlns:D=\"DAV:\"><D:href>mailto:test@example.com</D:href></D:owner>"
                .to_string(),
        }),
        ResourceLockOwnerInfo::Text(TextLockOwnerInfo {
            value: "user@example.com".to_string(),
        }),
    ] {
        let stored = serialize_resource_lock_owner_info(Some(&owner_info))
            .expect("owner payload should serialize")
            .expect("stored owner info should exist");
        let parsed = deserialize_resource_lock_owner_info(&sample_lock(Some(stored)))
            .expect("owner payload should deserialize");
        assert_eq!(parsed, Some(owner_info));
    }
}

#[test]
fn rejects_legacy_or_unknown_owner_payloads() {
    for raw in [
        "<D:owner xmlns:D=\"DAV:\"><D:href>mailto:test@example.com</D:href></D:owner>",
        "user@example.com",
        r#"{"kind":"legacy","value":"user@example.com"}"#,
    ] {
        let error = deserialize_resource_lock_owner_info(&sample_lock(Some(StoredLockOwnerInfo(
            raw.to_string(),
        ))))
        .expect_err("invalid owner payload should be rejected");
        assert!(
            error
                .to_string()
                .contains("deserialize resource lock owner payload")
        );
    }
}

#[tokio::test]
async fn expired_lock_is_replaced_and_generation_advances_once_per_commit() {
    let fixture = build_lock_test_fixture().await;
    acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::File {
                file_id: fixture.file.id,
            },
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        Some(Duration::seconds(-5)),
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("expired lock fixture should acquire");

    let replacement = lock(
        &fixture.state,
        aster_drive_model::types::EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        Some(Duration::seconds(30)),
    )
    .await
    .expect("expired lock should be replaced");

    let locks = lock_repo::find_all(fixture.state.writer_db())
        .await
        .expect("locks should load");
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].id, replacement.id);
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await,
        2
    );
}

#[tokio::test]
async fn expired_cleanup_is_idempotent_and_empty_database_needs_no_namespace() {
    let fixture = build_lock_test_fixture().await;
    assert_eq!(cleanup_expired(&fixture.state).await.unwrap(), 0);
    assert!(
        lock_namespace_repo::find_by_workspace(
            fixture.state.writer_db(),
            LockWorkspaceType::Personal,
            fixture.user.id,
        )
        .await
        .unwrap()
        .is_none()
    );
    let orphan_txn = aster_forge_db::transaction::begin_write(fixture.state.writer_db())
        .await
        .unwrap();
    let orphan_namespace = lock_namespace_repo::ensure_and_lock(
        &orphan_txn,
        LockWorkspaceType::Personal,
        fixture.user.id + 500_000,
    )
    .await
    .unwrap();
    aster_forge_db::transaction::commit(orphan_txn)
        .await
        .unwrap();
    assert_eq!(orphan_namespace.generation, 0);
    assert_eq!(cleanup_expired(&fixture.state).await.unwrap(), 0);
    assert_eq!(
        lock_namespace_repo::find_by_id(fixture.state.writer_db(), orphan_namespace.id)
            .await
            .unwrap()
            .unwrap()
            .generation,
        0
    );

    acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::File {
                file_id: fixture.file.id,
            },
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        Some(Duration::seconds(-1)),
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .unwrap();

    assert_eq!(cleanup_expired(&fixture.state).await.unwrap(), 1);
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await,
        2
    );
    assert!(
        lock_repo::find_all(fixture.state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(cleanup_expired(&fixture.state).await.unwrap(), 0);
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await,
        2
    );
}

#[tokio::test]
async fn expiry_cleanup_rechecks_a_lock_renewed_after_the_candidate_snapshot() {
    let fixture = build_lock_test_fixture_with_pool_size(4).await;
    let acquired = lock(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        Some(Duration::minutes(5)),
    )
    .await
    .unwrap();
    let cutoff = Utc::now();
    let mut expired: resource_lock::ActiveModel = acquired.clone().into();
    expired.timeout_at = Set(Some(cutoff - Duration::seconds(1)));
    let snapshot = expired.update(fixture.state.writer_db()).await.unwrap();

    // The old GET_LOCK expiry projection has already been selected. The real
    // holder renews successfully before cleanup obtains the namespace lock.
    let renewed = refresh_by_token_on(
        fixture.state.writer_db(),
        &acquired.token,
        Some(cutoff + Duration::minutes(10)),
    )
    .await
    .unwrap();
    let generation =
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await;
    super::cleanup::cleanup_expired_entity_namespaces(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        cutoff,
        [snapshot.namespace_id].into_iter().collect(),
    )
    .await
    .unwrap();
    let current = lock_repo::find_by_token(fixture.state.writer_db(), &renewed.token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.timeout_at, renewed.timeout_at);
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await,
        generation
    );
}

#[tokio::test]
async fn active_entity_lock_projection_stays_one_query() {
    let mut fixture = build_lock_test_fixture().await;
    lock(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        Some(Duration::minutes(5)),
    )
    .await
    .unwrap();
    let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = queries.clone();
    let mut db = fixture.state.writer_db().clone();
    db.set_metric_callback(move |info| observed.lock().unwrap().push(info.statement.sql.clone()));
    fixture.state.db_handles = aster_forge_db::DbHandles::single(db);
    let current = super::cleanup::load_after_expiry_cleanup(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(
        queries.lock().unwrap().len(),
        1,
        "normal WOPI lock projection must not add per-lock queries or transactions"
    );
}

#[tokio::test]
async fn holder_cleanup_advances_generation_for_surviving_namespace() {
    let fixture = build_lock_test_fixture().await;
    let target = LockTarget {
        workspace: LockWorkspace::Team {
            team_id: fixture.team.id,
        },
        root: LockRoot::WorkspaceRoot,
        depth: LockDepth::Infinity,
    };
    acquire(
        &fixture.state,
        target,
        LockMode::Shared,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .unwrap();
    let surviving_holder_id = fixture.user.id + 100_000;
    acquire(
        &fixture.state,
        target,
        LockMode::Shared,
        LockOrigin::WebDav,
        Some(surviving_holder_id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .unwrap();

    let txn = aster_forge_db::transaction::begin_write(fixture.state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        delete_all_held_by_on(&txn, fixture.user.id).await.unwrap(),
        1
    );
    aster_forge_db::transaction::commit(txn).await.unwrap();

    let remaining = lock_repo::find_by_owner(fixture.state.writer_db(), surviving_holder_id)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Team, fixture.team.id).await,
        3
    );

    let txn = aster_forge_db::transaction::begin_write(fixture.state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        delete_all_held_by_on(&txn, fixture.user.id + 200_000)
            .await
            .unwrap(),
        0
    );
    aster_forge_db::transaction::commit(txn).await.unwrap();
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Team, fixture.team.id).await,
        3
    );
}

#[tokio::test]
async fn deleting_team_workspace_namespace_removes_workspace_root_lock() {
    let fixture = build_lock_test_fixture().await;
    assert_eq!(
        fixture.user.id, fixture.team.id,
        "fresh fixture should exercise equal numeric IDs across workspace types"
    );
    let personal_root_lock = acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::WorkspaceRoot,
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .unwrap();
    let root_lock = acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Team {
                team_id: fixture.team.id,
            },
            root: LockRoot::WorkspaceRoot,
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .unwrap();

    let txn = aster_forge_db::transaction::begin_write(fixture.state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        delete_workspace_namespace_on(&txn, LockWorkspaceType::Team, fixture.team.id)
            .await
            .unwrap(),
        1
    );
    aster_forge_db::transaction::commit(txn).await.unwrap();

    assert!(
        lock_namespace_repo::find_by_workspace(
            fixture.state.writer_db(),
            LockWorkspaceType::Team,
            fixture.team.id,
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        lock_repo::find_by_token(fixture.state.writer_db(), &root_lock.token)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        lock_namespace_repo::find_by_workspace(
            fixture.state.writer_db(),
            LockWorkspaceType::Personal,
            fixture.user.id,
        )
        .await
        .unwrap()
        .is_some(),
        "deleting a team namespace must not delete the same numeric personal workspace"
    );
    assert!(
        lock_repo::find_by_token(fixture.state.writer_db(), &personal_root_lock.token)
            .await
            .unwrap()
            .is_some(),
        "the personal workspace lock must survive team namespace deletion"
    );

    let txn = aster_forge_db::transaction::begin_write(fixture.state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        delete_workspace_namespace_on(&txn, LockWorkspaceType::Team, fixture.team.id)
            .await
            .unwrap(),
        0
    );
    aster_forge_db::transaction::commit(txn).await.unwrap();
}

#[tokio::test]
async fn concurrent_workspace_namespace_delete_has_one_winner() {
    let fixture = build_lock_test_fixture_with_pool_size(4).await;
    let root_lock = acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Team {
                team_id: fixture.team.id,
            },
            root: LockRoot::WorkspaceRoot,
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .unwrap();

    let start = Arc::new(Barrier::new(3));
    let workspace_id = fixture.team.id;
    let first_db = fixture.state.writer_db().clone();
    let first_start = start.clone();
    let first = tokio::spawn(async move {
        first_start.wait().await;
        lock_namespace_repo::delete_by_workspace(&first_db, LockWorkspaceType::Team, workspace_id)
            .await
    });
    let second_db = fixture.state.writer_db().clone();
    let second_start = start.clone();
    let second = tokio::spawn(async move {
        second_start.wait().await;
        lock_namespace_repo::delete_by_workspace(&second_db, LockWorkspaceType::Team, workspace_id)
            .await
    });
    start.wait().await;

    let mut affected = [
        first.await.unwrap().unwrap(),
        second.await.unwrap().unwrap(),
    ];
    affected.sort_unstable();
    assert_eq!(affected, [0, 1]);
    assert!(
        lock_namespace_repo::find_by_workspace(
            fixture.state.writer_db(),
            LockWorkspaceType::Team,
            fixture.team.id,
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        lock_repo::find_by_token(fixture.state.writer_db(), &root_lock.token)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn team_root_lock_rolls_back_recreated_namespace_after_team_deletion() {
    let fixture = build_lock_test_fixture().await;
    team_repo::delete(fixture.state.writer_db(), fixture.team.id)
        .await
        .expect("team fixture should delete");

    let team_scope = crate::services::workspace::storage::WorkspaceStorageScope::Team {
        team_id: fixture.team.id,
        actor_user_id: fixture.user.id,
    };
    let team = crate::webdav::backend::lock::DbLockSystem::new_with_audit(
        fixture.state.clone(),
        team_scope,
        None,
        crate::services::ops::audit::AuditContext {
            user_id: fixture.user.id,
            ip_address: None,
            user_agent: None,
        },
    );
    let path = DavPath::new("/").unwrap();
    let target = resolve_webdav_target(&fixture.state, team_scope, &path).await;
    let credentials = webdav_credentials(fixture.user.id);
    assert!(
        matches!(
            team.lock(webdav_lock_request(
                &target,
                &credentials,
                std::time::Duration::from_secs(60),
                DavLockScope::Exclusive,
                DavTreeDepth::Infinity,
            ))
            .await,
            Err(DavLockError::Backend(_))
        ),
        "a root LOCK that resumes after team deletion must fail"
    );
    assert!(
        lock_namespace_repo::find_by_workspace(
            fixture.state.writer_db(),
            LockWorkspaceType::Team,
            fixture.team.id,
        )
        .await
        .unwrap()
        .is_none(),
        "failed root LOCK must roll back the recreated namespace"
    );
}

#[tokio::test]
async fn concurrent_webdav_locks_share_one_owner_quota_across_workspaces() {
    let fixture = build_lock_test_fixture_with_pool_size(4).await;
    apply_webdav_lock_limit(&fixture, "1");
    let mut personal = crate::webdav::backend::lock::DbLockSystem::new(
        fixture.state.clone(),
        fixture.user.id,
        None,
    );
    let team_scope = crate::services::workspace::storage::WorkspaceStorageScope::Team {
        team_id: fixture.team.id,
        actor_user_id: fixture.user.id,
    };
    let mut team = crate::webdav::backend::lock::DbLockSystem::new_with_audit(
        fixture.state.clone(),
        team_scope,
        None,
        crate::services::ops::audit::AuditContext {
            user_id: fixture.user.id,
            ip_address: None,
            user_agent: None,
        },
    );
    let transactions_started = Arc::new(Barrier::new(2));
    personal.set_lock_transaction_test_barrier(transactions_started.clone());
    team.set_lock_transaction_test_barrier(transactions_started);
    let path = DavPath::new("/").unwrap();
    let personal_target = resolve_webdav_target(
        &fixture.state,
        crate::services::workspace::storage::WorkspaceStorageScope::Personal {
            user_id: fixture.user.id,
        },
        &path,
    )
    .await;
    let team_target = resolve_webdav_target(&fixture.state, team_scope, &path).await;
    let credentials = webdav_credentials(fixture.user.id);
    let start = Arc::new(Barrier::new(3));
    let personal_start = start.clone();
    let personal_credentials = credentials.clone();
    let personal_task = tokio::spawn(async move {
        personal_start.wait().await;
        personal
            .lock(webdav_lock_request(
                &personal_target,
                &personal_credentials,
                std::time::Duration::from_secs(60),
                DavLockScope::Exclusive,
                DavTreeDepth::Infinity,
            ))
            .await
    });
    let team_start = start.clone();
    let team_task = tokio::spawn(async move {
        team_start.wait().await;
        team.lock(webdav_lock_request(
            &team_target,
            &credentials,
            std::time::Duration::from_secs(60),
            DavLockScope::Exclusive,
            DavTreeDepth::Infinity,
        ))
        .await
    });
    start.wait().await;

    let (personal_result, team_result) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(personal_task, team_task)
        })
        .await
        .expect("the quota race should not deadlock");
    let personal_result = personal_result.unwrap();
    let team_result = team_result.unwrap();
    let results = [personal_result, team_result];
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(DavLockError::LimitExceeded)))
            .count(),
        1
    );
    assert_eq!(
        lock_repo::count_active_by_owner(fixture.state.writer_db(), fixture.user.id, Utc::now())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn lock_null_quota_failure_cleans_staged_empty_file() {
    let fixture = build_lock_test_fixture().await;
    crate::services::storage_policy::policy::ensure_policy_groups_seeded(
        fixture.state.system_config(),
        fixture.state.writer_db(),
    )
    .await
    .expect("policy groups should be seeded for lock-null storage");
    fixture
        .state
        .policy_snapshot
        .reload(
            fixture.state.writer_db(),
            fixture.state.driver_registry.connectors(),
        )
        .await
        .expect("policy snapshot should include the lock-null storage policy");
    apply_webdav_lock_limit(&fixture, "1");
    let lock_system = crate::webdav::backend::lock::DbLockSystem::new(
        fixture.state.clone(),
        fixture.user.id,
        None,
    );
    let missing_path = DavPath::new("/quota-race.txt").unwrap();
    let missing_target = resolve_webdav_target(
        &fixture.state,
        crate::services::workspace::storage::WorkspaceStorageScope::Personal {
            user_id: fixture.user.id,
        },
        &missing_path,
    )
    .await;
    let credentials = webdav_credentials(fixture.user.id);

    acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::File {
                file_id: fixture.file.id,
            },
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("competing lock should consume the single active-lock quota");

    let policy = storage_policy::Entity::find()
        .one(fixture.state.writer_db())
        .await
        .unwrap()
        .unwrap();
    let local = crate::storage::connectors::resolve_local_filesystem_projection(
        fixture.state.driver_registry.connectors(),
        &policy,
    )
    .unwrap()
    .expect("lock test policy should use the local connector");
    let storage_root = std::path::PathBuf::from(local.base_path);
    let before = snapshot_dir_tree(&storage_root).unwrap();

    let result = lock_system
        .lock(webdav_lock_request(
            &missing_target,
            &credentials,
            std::time::Duration::from_secs(60),
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
        ))
        .await;
    assert!(
        matches!(result, Err(DavLockError::LimitExceeded)),
        "lock-null quota race should fail with LimitExceeded, got {result:?}"
    );

    assert!(
        crate::db::repository::file_repo::find_by_name_in_folder(
            fixture.state.writer_db(),
            fixture.user.id,
            None,
            "quota-race.txt",
        )
        .await
        .unwrap()
        .is_none(),
        "quota rejection must not create the lock-null file"
    );
    assert_eq!(
        lock_repo::count_active_by_owner(fixture.state.writer_db(), fixture.user.id, Utc::now(),)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        snapshot_dir_tree(&storage_root).unwrap(),
        before,
        "quota rejection must clean the staged lock-null object"
    );
}

#[tokio::test]
async fn expired_webdav_lock_does_not_consume_owner_quota() {
    let fixture = build_lock_test_fixture().await;
    apply_webdav_lock_limit(&fixture, "1");
    let expired = acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::File {
                file_id: fixture.file.id,
            },
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        Some(Duration::seconds(-1)),
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .unwrap();
    let expires_at = expired
        .timeout_at
        .expect("the quota boundary fixture should have a timeout");
    assert_eq!(
        lock_repo::count_active_by_owner(fixture.state.writer_db(), fixture.user.id, expires_at,)
            .await
            .unwrap(),
        0,
        "a lock expiring exactly at the quota cutoff must be treated as expired"
    );

    let team_scope = crate::services::workspace::storage::WorkspaceStorageScope::Team {
        team_id: fixture.team.id,
        actor_user_id: fixture.user.id,
    };
    let team = crate::webdav::backend::lock::DbLockSystem::new_with_audit(
        fixture.state.clone(),
        team_scope,
        None,
        crate::services::ops::audit::AuditContext {
            user_id: fixture.user.id,
            ip_address: None,
            user_agent: None,
        },
    );
    let path = DavPath::new("/").unwrap();
    let target = resolve_webdav_target(&fixture.state, team_scope, &path).await;
    let credentials = webdav_credentials(fixture.user.id);
    let active: DavLockAcquireResult = team
        .lock(webdav_lock_request(
            &target,
            &credentials,
            std::time::Duration::from_secs(60),
            DavLockScope::Exclusive,
            DavTreeDepth::Infinity,
        ))
        .await
        .expect("expired locks must not consume the active-lock quota");

    assert_ne!(active.lock.token, expired.token);
    assert_eq!(
        lock_repo::count_active_by_owner(fixture.state.writer_db(), fixture.user.id, Utc::now())
            .await
            .unwrap(),
        1
    );
    assert!(
        lock_repo::find_by_token(fixture.state.writer_db(), &expired.token)
            .await
            .unwrap()
            .is_some(),
        "quota counting must ignore expiry without relying on cleanup timing"
    );
}

#[tokio::test]
async fn exclusive_and_shared_compatibility_is_enforced() {
    let fixture = build_lock_test_fixture().await;
    let target = LockTarget {
        workspace: LockWorkspace::Personal {
            user_id: fixture.user.id,
        },
        root: LockRoot::File {
            file_id: fixture.file.id,
        },
        depth: LockDepth::Resource,
    };
    acquire(
        &fixture.state,
        target,
        LockMode::Shared,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("first shared lock should acquire");
    acquire(
        &fixture.state,
        target,
        LockMode::Shared,
        LockOrigin::WebDav,
        Some(fixture.user.id + 1),
        None,
        None,
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("second shared lock should acquire");

    let error = acquire(
        &fixture.state,
        target,
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        None,
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect_err("exclusive lock should conflict with active shared locks");
    assert!(matches!(
        error,
        crate::errors::AsterError::ResourceLocked(_)
    ));
}

#[tokio::test]
async fn protocol_locks_require_their_internal_token_not_a_matching_holder() {
    let fixture = build_lock_test_fixture().await;
    let target = LockTarget {
        workspace: LockWorkspace::Personal {
            user_id: fixture.user.id,
        },
        root: LockRoot::File {
            file_id: fixture.file.id,
        },
        depth: LockDepth::Resource,
    };
    let webdav_lock = acquire(
        &fixture.state,
        target,
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("WebDAV lock should acquire");

    let error = enforce_file_mutation(
        fixture.state.writer_db(),
        &fixture.file,
        &LockMutationCredentials::HolderUser(fixture.user.id).submitted(),
    )
    .await
    .expect_err("matching holder must not authorize a WebDAV lock");
    assert!(matches!(
        error,
        crate::errors::AsterError::ResourceLocked(_)
    ));

    enforce_file_mutation(
        fixture.state.writer_db(),
        &fixture.file,
        &LockMutationCredentials::SubmittedTokens(vec![webdav_lock.token]).submitted(),
    )
    .await
    .expect("the internal WebDAV lock token should authorize the mutation");
}

#[tokio::test]
async fn folder_infinity_lock_conflicts_with_descendant_file_lock() {
    let fixture = build_lock_test_fixture().await;
    acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::Folder {
                folder_id: fixture.folder.id,
            },
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::WebDav,
        Some(fixture.user.id),
        None,
        None,
        Some("/docs".to_string()),
    )
    .await
    .expect("folder infinity lock should acquire");

    let error = lock(
        &fixture.state,
        aster_drive_model::types::EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        None,
    )
    .await
    .expect_err("descendant file lock should conflict");
    assert!(matches!(
        error,
        crate::errors::AsterError::ResourceLocked(_)
    ));
}

#[tokio::test]
async fn token_unlock_force_unlock_refresh_and_replace_update_generation() {
    let fixture = build_lock_test_fixture().await;
    let first = lock(
        &fixture.state,
        aster_drive_model::types::EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        None,
    )
    .await
    .expect("file lock should acquire");
    let refreshed_at = Utc::now() + Duration::minutes(5);
    let refreshed =
        refresh_by_token_on(fixture.state.writer_db(), &first.token, Some(refreshed_at))
            .await
            .expect("lock should refresh");
    assert_eq!(refreshed.timeout_at, Some(refreshed_at));
    let replaced_at = Utc::now() + Duration::minutes(10);
    let replacement_owner = ResourceLockOwnerInfo::Wopi(WopiLockOwnerInfo {
        app_key: "onlyoffice".to_string(),
        lock: "replacement-lock".to_string(),
    });
    let replaced = replace_owner_info_and_timeout_by_token_on(
        fixture.state.writer_db(),
        &first.token,
        replacement_owner.clone(),
        Some(replaced_at),
    )
    .await
    .expect("lock owner payload should replace");
    assert_eq!(replaced.timeout_at, Some(replaced_at));
    assert_eq!(
        deserialize_resource_lock_owner_info(&replaced).expect("owner payload should deserialize"),
        Some(replacement_owner)
    );
    unlock_by_token(&fixture.state, &first.token)
        .await
        .expect("token unlock should succeed");

    let second = lock(
        &fixture.state,
        aster_drive_model::types::EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        None,
    )
    .await
    .expect("second file lock should acquire");
    force_unlock(&fixture.state, second.id)
        .await
        .expect("force unlock should succeed");

    assert!(
        lock_repo::find_all(fixture.state.writer_db())
            .await
            .expect("locks should load")
            .is_empty()
    );
    assert_eq!(
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await,
        6
    );
}

#[tokio::test]
async fn lock_projection_cache_miss_then_hit_uses_one_fill() {
    let mut fixture = build_lock_test_fixture().await;
    let cache = Arc::new(ProjectionCacheSpy::new(false));
    fixture.state.cache = cache.clone();
    lock(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        None,
    )
    .await
    .expect("file lock should acquire");

    assert!(matches!(
        projected_file_state(&fixture).await,
        ResourceLockState::Direct { .. }
    ));
    assert!(matches!(
        projected_file_state(&fixture).await,
        ResourceLockState::Direct { .. }
    ));
    assert_eq!(cache.get_calls.load(Ordering::Relaxed), 2);
    assert_eq!(cache.set_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn malformed_or_unavailable_lock_projection_cache_falls_back_to_database() {
    let mut fixture = build_lock_test_fixture().await;
    let lock = lock(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        None,
    )
    .await
    .expect("file lock should acquire");
    let generation =
        namespace_generation(&fixture, LockWorkspaceType::Personal, fixture.user.id).await;
    let key = format!(
        "resource_lock_projection:{}:{generation}",
        lock.namespace_id
    );
    fixture
        .state
        .cache()
        .set_bytes(&key, b"not-json".to_vec(), Some(300))
        .await;

    assert!(matches!(
        projected_file_state(&fixture).await,
        ResourceLockState::Direct { .. }
    ));
    let repaired = fixture
        .state
        .cache()
        .get::<serde_json::Value>(&key)
        .await
        .expect("malformed cache entry should be replaced");
    assert!(repaired.is_array());

    let unavailable = Arc::new(ProjectionCacheSpy::new(true));
    fixture.state.cache = unavailable.clone();
    assert!(matches!(
        projected_file_state(&fixture).await,
        ResourceLockState::Direct { .. }
    ));
    assert_eq!(unavailable.get_calls.load(Ordering::Relaxed), 1);
    assert_eq!(unavailable.set_calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn lock_projection_generation_change_ignores_stale_cached_timeout() {
    let fixture = build_lock_test_fixture().await;
    let lock = lock(
        &fixture.state,
        EntityType::File,
        fixture.file.id,
        Some(fixture.user.id),
        None,
        Some(Duration::minutes(1)),
    )
    .await
    .expect("file lock should acquire");
    let first_state = projected_file_state(&fixture).await;
    let refreshed_at = Utc::now() + Duration::minutes(10);
    refresh_by_token_on(fixture.state.writer_db(), &lock.token, Some(refreshed_at))
        .await
        .expect("lock should refresh");

    let refreshed_state = projected_file_state(&fixture).await;
    assert_ne!(first_state, refreshed_state);
    assert_eq!(
        refreshed_state,
        ResourceLockState::Direct {
            mode: LockMode::Exclusive,
            expires_at: Some(refreshed_at),
        }
    );
}

#[tokio::test]
async fn team_workspace_root_lifecycle_and_missing_team_are_distinguished() {
    let fixture = build_lock_test_fixture().await;
    let target = LockTarget {
        workspace: LockWorkspace::Team {
            team_id: fixture.team.id,
        },
        root: LockRoot::WorkspaceRoot,
        depth: LockDepth::Infinity,
    };
    let root_lock = acquire(
        &fixture.state,
        target,
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .expect("team workspace root should lock");
    assert_eq!(root_lock.root_kind, LockRootKind::WorkspaceRoot);
    unlock_by_token(&fixture.state, &root_lock.token)
        .await
        .expect("team workspace root should unlock by token");

    let error = acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Team {
                team_id: fixture.team.id + 100_000,
            },
            root: LockRoot::WorkspaceRoot,
            depth: LockDepth::Infinity,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .expect_err("missing team target should be reported");
    assert!(matches!(
        error,
        crate::errors::AsterError::RecordNotFound(_)
    ));
}

#[tokio::test]
async fn workspace_root_lock_blocks_root_membership_creation() {
    let fixture = build_lock_test_fixture().await;
    acquire(
        &fixture.state,
        LockTarget {
            workspace: LockWorkspace::Personal {
                user_id: fixture.user.id,
            },
            root: LockRoot::WorkspaceRoot,
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        None,
        Some("/".to_string()),
    )
    .await
    .expect("workspace root lock should acquire");

    let error = crate::services::files::folder::create_in_scope(
        &fixture.state,
        crate::services::workspace::storage::WorkspaceStorageScope::Personal {
            user_id: fixture.user.id,
        },
        "blocked-at-root",
        None,
        crate::services::files::lock::LockMutationCredentials::None,
        crate::services::workspace::activity::ActivitySource::Rest,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await
    .expect_err("workspace root lock should block root membership changes");
    assert!(matches!(
        error,
        crate::errors::AsterError::ResourceLocked(_)
    ));
}
