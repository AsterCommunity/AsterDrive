# 后台任务 API

以下路径都相对于 `/api/v1`，且都需要认证。

这组接口负责“列出现有任务、查看详情、重试失败或已取消任务”。真正创建任务的入口分散在其他模块里，管理员还可以通过存储迁移接口创建一类特殊任务。

## 个人空间

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/tasks` | 分页列出当前用户个人空间任务 |
| `GET` | `/tasks/{id}` | 读取单个个人空间任务 |
| `POST` | `/tasks/{id}/retry` | 重试失败或已取消的个人空间任务 |
| `POST` | `/tasks/offline-download` | 创建个人空间链接导入任务 |

## 团队空间

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/teams/{team_id}/tasks` | 分页列出指定团队任务 |
| `GET` | `/teams/{team_id}/tasks/{id}` | 读取单个团队任务 |
| `POST` | `/teams/{team_id}/tasks/{id}/retry` | 重试失败或已取消的团队任务 |
| `POST` | `/teams/{team_id}/tasks/offline-download` | 创建团队空间链接导入任务 |

## 谁会创建这些任务

当前最常见的创建入口有：

- `POST /batch/archive-compress`
- `POST /teams/{team_id}/batch/archive-compress`
- `POST /files/{id}/extract`
- `POST /teams/{team_id}/files/{id}/extract`
- `GET /files/{id}/archive-preview`
- `GET /teams/{team_id}/files/{id}/archive-preview`
- `GET /s/{token}/archive-preview`
- `GET /s/{token}/files/{file_id}/archive-preview`
- `GET /files/{id}/thumbnail`
- `GET /teams/{team_id}/files/{id}/thumbnail`
- `GET /s/{token}/thumbnail`
- `GET /s/{token}/files/{file_id}/thumbnail`
- `GET /files/{id}/image-preview`
- `GET /teams/{team_id}/files/{id}/image-preview`
- `GET /s/{token}/image-preview`
- `GET /s/{token}/files/{file_id}/image-preview`
- `GET /files/{id}/media-metadata`
- `GET /teams/{team_id}/files/{id}/media-metadata`
- `GET /s/{token}/media-metadata`
- `GET /s/{token}/files/{file_id}/media-metadata`
- `POST /tasks/offline-download`
- `POST /teams/{team_id}/tasks/offline-download`
- `DELETE /trash`
- `DELETE /teams/{team_id}/trash`
- `POST /admin/storage-migrations`
- `POST /admin/file-blobs/maintenance`

另外，系统内部还会创建或记录：

- `thumbnail_generate`
- `image_preview_generate`
- `media_metadata_extract`
- `folder_tree_mutation`
- `storage_policy_migration`
- `storage_policy_forced_purge`
- `storage_policy_temp_cleanup`
- `blob_maintenance`
- `offline_download`

`system_runtime` 是已退役的历史任务类型，仅作为 API 过滤值保留，不再创建或执行。

缩略图、图片预览和媒体元数据任务虽然常由用户访问接口触发，但仍按 blob 级缓存任务处理，通常没有创建者，API 返回的 `creator` 为 `null`，普通用户 `/tasks` 列表通常看不到；管理员可以在 `/api/v1/admin/tasks` 看全部任务。

## 存储迁移任务结果

`storage_policy_migration` 是管理员通过 `/api/v1/admin/storage-migrations` 创建的后台任务，负责把一个存储策略下的 blob 迁移到另一个策略。它有独立的 checkpoint，可通过 `/api/v1/admin/storage-migrations/{task_id}/resume` 继续执行。

迁移任务的 `result` 是 `StoragePolicyMigrationTaskResult`，当前包括：

- `source_policy_id`
- `target_policy_id`
- `scanned_blobs`
- `migrated_blobs`
- `merged_blobs`
- `skipped_blobs`
- `failed_blobs`
- `migrated_bytes`
- `renamed_opaque_blobs`

`renamed_opaque_blobs` 表示执行阶段遇到目标策略已有相同 opaque key 的源 blob 数量。Opaque key 不代表内容哈希，不能跨策略合并；这类 blob 会复制到目标策略的新 `migration-...` key，并在 checkpoint / result 中累计。

`storage_policy_temp_cleanup` 只在管理员用 `DELETE /admin/policies/{id}?force=true` 强制删除存储策略，且仍有临时对象或 multipart upload 需要延后清理时创建。它会先等待预签名 URL 的安全窗口过期，再按删除前保存的策略快照清理对象。

## 离线下载

`offline_download` 是“从链接导入”任务。创建请求体是 `CreateOfflineDownloadTaskParams`：

```json
{
  "url": "https://example.com/file.zip",
  "filename": "file.zip",
  "target_folder_id": 12,
  "expected_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
}
```

其中 `filename`、`target_folder_id` 和 `expected_sha256` 都可省略。服务端会把源地址脱敏后写入 `payload.source_display_url`，任务完成后 `result` 会包含导入后的 `file_id`、`file_name`、`folder_id`、`file_path`、`source_display_url`、`content_length`、实际 `sha256` 和 `download_engine`。`result.source_display_url` 与 `payload.source_display_url` 一致，敏感 URL 参数和认证信息已移除，适合在 UI 中展示；aria2 GID 等内部运行时状态写入 Forge 任务行的 `aster_forge_tasks.state_json` 供诊断使用，但不作为公开字段返回。

链接导入引擎由管理员运行时注册表决定，任务 API 不需要也不能指定引擎。注册表可以启用内置下载器、aria2 或二者按顺序兜底；如果所有引擎都关闭，创建请求会在插入后台任务前被拒绝。无论使用哪个引擎，引擎切换都不会改变任务类型、创建请求体和 `payload` 结构。任务运行中会把当前选中的引擎写入内部状态，成功后写入 `result.download_engine`，这样任务展示可以显示实际使用的下载器。aria2 执行期的 GID 也会写入 `aster_forge_tasks.state_json`，用于失败诊断和恢复边界，不作为公开 API 字段返回。

## 分页

`GET /tasks` 和团队任务列表使用 cursor 分页：

- `limit`：默认 `20`，上限受运行时配置 `task_list_max_limit` 控制（默认 `100`）
- `after_id`：上一页最后一条任务的 id

响应是 `CursorPage`：`items`、`total`、`limit` 和 `next_cursor`（`{ "id": <id> }` 或 `null`）。`items` 中的普通任务条目是 `{ "entry": "task", ...TaskInfo 字段 }`；无法解码或已不再支持的 kind 会保留为 `{ "entry": "undecodable", "id": <id> }`。

当前实现细节：

- 个人接口只会返回当前用户的工作区任务
- 团队接口只会返回 `team_id = {team_id}` 的任务

## `TaskInfo`

列表和详情都会返回 `TaskInfo`，当前主要字段包括：

- `id`
- `kind`
- `status`
- `display_name`
- `creator`
- `team_id`
- `share_id`
- `progress_current`
- `progress_total`
- `progress_percent`
- `status_text`
- `presentation`
- `attempt_count`
- `max_attempts`
- `last_error`
- `payload`
- `result`
- `steps`
- `can_retry`
- `can_cancel`
- `lease_expires_at`
- `started_at`
- `finished_at`
- `created_at`
- `updated_at`

其中：

- `creator` 是创建者用户摘要；系统运行任务和缩略图任务通常为 `null`
- `payload` / `result` 已经是结构化对象，不再是旧文档里说的 `payload_json` / `result_json`
- `presentation` 是任务标题和状态的可本地化展示元数据；`status_text` 是旧版纯文本状态
- 执行期内部状态不会出现在 `TaskInfo` 里；例如 aria2 引擎的 GID 会持久化在 `aster_forge_tasks.state_json`，但不会放进 `payload` 或 `result`
- 离线下载成功后的 `result.download_engine` 是公开的下载器名称，不是 aria2 内部状态
- `steps` 会给出更细的阶段状态、阶段进度和阶段文案
- `can_retry = true` 适用于允许手动重试的 failed 任务和已确认取消的 canceled 任务；`can_cancel` 表示是否允许发起取消请求
- `progress_total <= 0` 时，成功任务的 `progress_percent` 会直接视为 `100`

## 当前任务类型

当前代码里的 `BackgroundTaskKind` 有十四种：

- `archive_extract`
- `archive_compress`
- `archive_preview_generate`
- `thumbnail_generate`
- `image_preview_generate`
- `media_metadata_extract`
- `trash_purge_all`
- `folder_tree_mutation`
- `storage_policy_temp_cleanup`
- `storage_policy_migration`
- `storage_policy_forced_purge`
- `blob_maintenance`
- `offline_download`
- `system_runtime`（已退役，仅保留为 API 过滤值）

当前 `BackgroundTaskStatus` 有七种：

- `pending`
- `processing`
- `canceling`
- `retry`
- `succeeded`
- `failed`
- `canceled`

对普通用户来说，最常见的是前两种：

- `archive_extract`：解压归档文件到工作空间目录
- `archive_compress`：把一组选中资源打包并写回工作空间
- `archive_preview_generate`：异步扫描 ZIP 文件并把只读 manifest 缓存在实体属性里
- `thumbnail_generate`：异步生成列表 / 卡片缩略图并按 blob 缓存
- `image_preview_generate`：异步生成预览面板使用的大图 WebP 并按 blob 缓存
- `media_metadata_extract`：异步解析图片 / 音频 / 视频基础元数据并把结果按 blob 缓存；`media_metadata_enabled` 是总开关，具体图片 / 音频 / 视频处理器、后缀绑定和 `ffprobe` 命令由 `media_processing_registry_json` 控制，缺失时缓存为 `unsupported`
- `trash_purge_all`：异步清空个人或团队回收站，完成后发布一次 `sync.required` 存储变更事件
- `folder_tree_mutation`：异步执行大目录树删除或从回收站恢复
- `storage_policy_temp_cleanup`：强制删除存储策略后，兜底清理遗留的临时对象和 multipart upload
- `storage_policy_migration`：管理员发起的跨策略 blob 迁移任务，支持 checkpoint 恢复
- `storage_policy_forced_purge`：管理员确认的高风险永久清除，删除仍引用失效策略的文件历史、blob 元数据和策略本身
- `blob_maintenance`：管理员发起的 blob 维护任务，支持完整性检查、引用计数修复和孤儿 blob 清理
- `offline_download`：从 HTTP/HTTPS 链接下载文件并导入到工作空间；默认内置引擎会流式下载到临时文件，再做 SHA-256 校验和入库，不会把整文件先塞进内存；如果管理员启用 aria2，引擎差异对任务 API 透明

## `POST /tasks/{id}/retry`

这条接口和团队对应版本接受失败或已确认取消的任务：

- 只有 `status = failed` 且重试策略允许手动重试的任务，或 `status = canceled` 的任务才能重试
- 成功重试后，任务会被重置回待执行状态（进度、结果和失败信息清空）

其他状态返回 `400`；重试期间发生并发状态变化时返回 `409`。

## 当前实现现状

有两件事别搞混：

- `/batch/archive-download` 及团队对应接口走的是“短期 stream ticket + 直接 ZIP 流下载”，不会创建后台任务记录
- `/batch/archive-compress` 和 `/files/{id}/extract` 才会真正创建这里能看到的后台任务
- `/files/{id}/archive-preview` 和公开分享归档预览接口第一次命中未生成缓存时，会创建 `archive_preview_generate`；接口本身返回 `202`，前端应稍后重试原接口，而不是轮询任务详情作为唯一入口
- `/files/{id}/image-preview`、团队空间和公开分享对应接口第一次命中未生成缓存时，会创建 `image_preview_generate`；接口本身返回 `202`，前端应稍后重试原接口
- `DELETE /trash` 和团队对应接口不会同步清空回收站，而是创建 `trash_purge_all` 任务并返回 `TaskInfo`
- `/tasks/offline-download` 和团队对应接口会创建 `offline_download` 任务并立即返回 `TaskInfo`；前端应在任务中心展示进度，不要等待请求同步完成下载；引擎选择由管理员配置控制，不应由客户端请求体传入
- `/admin/storage-migrations/dry-run` 只做预检查，不创建任务；`POST /admin/storage-migrations` 才会创建 `storage_policy_migration`
- `POST /admin/file-blobs/maintenance` 会创建 `blob_maintenance`，`integrity_check` 不写入 blob，`ref_count_reconcile` 只修正引用计数，`orphan_cleanup` 会先重新核算引用再清理仍然无引用的 blob

所以如果你只用了下载 ticket 打包链路，任务列表为空是正常现象；如果你用了压缩 / 解压链路，列表就应该能看到对应任务。

## 协作取消

个人/团队任务新增 `POST /api/v1/tasks/{id}/cancel` / `POST /api/v1/teams/{team_id}/tasks/{id}/cancel`。`TaskInfo.can_cancel` 由后端提供。排队任务直接 Canceled，运行任务先 Canceling 后由 owner 确认，重复请求幂等，成功/失败终态返回 `409` 拒绝请求。取消中继续轮询且不可重试；Canceled 可手动 retry，保留同 TaskID 的发布 checkpoint 和已提交产物。系统维护不支持 workspace 取消。取消不是回滚。
