# AsterDrive 关键模块设计说明

本文补充[架构概览](./index.md)的全局视角，专门解释几个已经落地、但仅靠看目录和接口名很难迅速建立正确心智模型的核心模块。

文件归属、业务修改摘要与审计的存储和事务边界见[工作空间活动与文件归属](./workspace-activities.md)。新增文件/目录写入入口时，同时检查该契约与跨数据库迁移 CLI 的表清单。

这里描述的是当前仓库的实现设计，不是未来计划，也不是理想化重写方案。

当前覆盖八块：

- 统一工作空间存储链路
- 存储驱动抽象与扩展能力
- 分享服务
- 后台任务系统
- 存储策略迁移任务
- 管理员文件 / Blob 可观测
- `doctor` / 一致性审计
- 跨数据库迁移 CLI

如果你只是想知道“请求从哪里进来、代码应该改在哪一层”，先看[架构概览](./index.md)。如果你已经知道入口，但还不清楚模块内部为什么这么拆、边界为什么这样收，继续看本文。

## 1. 统一工作空间存储链路

对应代码主要在：

- `src/services/workspace/scope/`
- `src/services/workspace/storage/`
- `src/services/workspace/models.rs`
- `src/services/workspace/storage_core/`
- `src/services/files/file/*`
- `src/services/files/folder/*`

### 设计目标

这条链路解决的是一个很具体的问题：个人空间和团队空间的文件语义高度相似，但权限、配额归属、默认策略组归属并不一样。

如果为两类空间分别维护两套完整 service，会很快遇到几个坏处：

- 文件、文件夹、上传、分享、回收站、任务这些规则需要重复实现
- 新功能很容易先补一条链路，另一条链路补漏
- 行为回归时，个人空间和团队空间会逐渐漂移

当前设计的核心思路是：

1. route 层只负责把请求映射成一个 `WorkspaceStorageScope`
2. service 层尽量复用统一的文件主链路
3. 只有确实依赖空间身份差异的地方，才在 scope 分支里展开

### 核心抽象：`WorkspaceStorageScope`

`WorkspaceStorageScope` 只有两种形态：

- `Personal { user_id }`
- `Team { team_id, actor_user_id }`

这个类型不是为了省参数，而是为了把“资源属于谁”和“操作人是谁”这两个维度固定下来。

在个人空间里，两者通常是同一个用户；在团队空间里，两者不再相同：

- `team_id` 表示资源归属的工作空间
- `actor_user_id` 表示发起操作的成员

因此很多函数只要接收一个 `scope`，就已经拿到了后续权限判断所需的最小完整上下文。

### 分层拆法

统一存储链路目前按三层拆开：

1. `workspace::scope`
   负责 scope 访问校验，以及“某个 file/folder 是否属于这个空间”
2. `workspace::storage`
   负责把上传、落盘、预上传 blob、multipart 等入口拼成统一工作流
3. `workspace::storage_core`
   负责策略解析、配额读写、blob / 文件记录创建等较稳定的核心动作

这样拆的原因不是“按文件大小切模块”，而是为了把三类变化频率不同的逻辑分开：

- scope 规则随团队功能演进而变化
- 上传方式和接入路径会继续增加
- 核心落盘与计费规则相对稳定，应该成为底座

### 关键工作流

不管入口是 REST 上传、目录上传、WebDAV flush，还是后台归档导入，这条链路都尽量收敛到同一套语义：

1. 先确认 scope 可访问
2. 校验目标文件夹是否在当前空间内
3. 解析文件最终应落到哪条存储策略
4. 根据驱动类型和策略选上传方式
5. 创建或复用 blob
6. 创建 / 覆盖 `files` 记录
7. 更新个人或团队的 `storage_used`
8. 事务外做存储副作用清理、变更通知等补充动作

这里有几个容易误解的点：

- 个人空间与团队空间共用同一条文件主链路，但配额归属不同
- 文件夹可以覆盖策略；否则才回退到用户默认策略或团队策略组
- 本地存储支持可选内容去重；对象存储、OneDrive 和 Remote 路径默认不做内容去重
- “上传成功”不是只看对象写进了存储，还必须包含数据库状态转换和配额落账

### 为什么策略解析放在统一链路里

策略选择不是纯配置读取，而是业务语义的一部分。它同时影响：

- 文件内容最终写到哪种存储驱动
- 是否允许当前大小的文件
- 是否启用本地内容去重
- 配额统计记到谁头上

如果把策略解析下沉到 route 层，调用方必须自己维护“文件夹覆盖优先于默认策略组”这套规则，很容易出现同一个仓库里多套策略决策。

当前约束是：

1. 先看目标文件夹是否显式绑定策略
2. 个人空间走用户绑定策略 / 策略组
3. 团队空间走团队绑定策略组

这样做的结果是，策略决策始终和工作空间语义同处一层，不会散落在 API handler、repo 或驱动实现里。

### 为什么配额检查是两段式

文件写入涉及外部存储副作用，单纯依赖事务内最后一刻再判断会让用户在明显超额时仍走完整上传流程，体验和资源消耗都不好。

因此当前设计故意做成两段：

- 事务外先做一次 fast-fail
- 事务内在最终写入前再做权威校验

这意味着外层检查只负责减少无效工作，不负责给出最终一致性承诺；最终承诺仍然由事务内检查和原子更新承担。

### 关键约束

这条链路目前依赖几个不应轻易破坏的约束：

- scope 校验必须先于资源访问
- `files` / `folders` 的空间归属判断不能绕过 `ensure_*_scope`
- 配额写入必须和文件记录创建保持一致
- 本地去重只是一种存储策略能力，不是全局默认行为
- 事务内完成数据库落账，事务外处理不可回滚的副作用

如果未来要加新的文件入口，优先问题不是“这个接口放哪”，而是“它能不能复用这条统一链路”；只有在业务语义确实不同的时候才应该新开支线。

## 2. 存储驱动抽象与扩展能力

对应代码主要在：

- `crates/aster_drive_storage/src/traits/driver.rs`
- `crates/aster_drive_storage/src/traits/extensions.rs`
- `crates/aster_drive_storage/src/traits/multipart.rs`
- `crates/aster_drive_storage/src/error.rs`
- `src/storage/metrics_driver.rs`
- `src/storage/registry.rs`

### 这一层管什么、不管什么

`StorageDriver` 只描述“一个已经配置好的存储后端如何读写对象”。trait、扩展能力、connector descriptor、对象 key helper 和 `StorageError` 由 `aster_drive_storage` crate 所有；endpoint、bucket、凭据、OAuth token 在 driver 构建前就必须由根包 connector / registry 准备好。管理端表单字段、授权流程、连接测试和具体后端构造仍属于产品实现，不进入共享 contract crate。

判断一项能力放哪儿时，先问一句：它是不是“已配置存储上的运行期对象能力”？是，才放 driver 扩展；否则放 connector / descriptor。这个边界避免了 driver trait 被管理端需求慢慢撑成万能接口。

### Connector 配置与凭据生命周期

Connector 同时拥有策略配置和凭据格式，但二者不是同一个 schema。`config_schema_version` 只描述 `storage_config` 中的 connector 配置；需要持久化凭据的 connector 另外声明 `credential_schema_version`，用于凭据 envelope、加密 AAD、迁移和解码。只升级 endpoint、bucket 或行为选项等配置字段时，不应让已有凭据失效；只有凭据 payload 本身变化时才提升凭据版本，并由 connector 负责显式迁移。

强制删除策略后，临时对象或 multipart upload 可能要等 presigned URL 过期后再清理。此时后台任务不能依赖已经删除的 policy 或 credential row。需要静态凭据的 connector 会在删除事务前生成 connector-owned cleanup snapshot：snapshot 只携带原有 ciphertext 和恢复 driver 所需的非敏感配置，仍使用原 policy id、connector id 和凭据 schema 绑定 AAD，不把解密后的 secret 写进任务 payload。任务创建前必须验证所需 snapshot 存在，防止持久化一个注定无法执行的清理任务。

### 核心 trait 保持最小

`StorageDriver` 的必实现方法只有 `put` / `get` / `get_stream` / `delete` / `exists` / `metadata` 这组基础对象操作。其余都是带默认实现的可覆盖项：

- `get_range` / `supports_efficient_range`：默认基于 `get_stream` 丢弃前缀字节，支持原生 Range 或可 seek 的驱动应覆盖
- `copy_object`：默认 get + put，支持 server-side copy 的驱动应覆盖
- `readiness_check`：默认直接成功；只应做本地低成本检查，不许在默认实现里加远端 I/O
- `capacity_info`：默认返回 `Unsupported` 错误，不允许静默猜测或 panic

只有所有存储后端都必须支持的能力，才允许直接加进核心 trait。

### 可选能力走 `extensions()` bundle

并非每个驱动都能做 presigned URL、路径列举、流式上传或 provider 原生缩略图。这些可选能力各自是独立的 extension trait，驱动通过唯一的 `extensions()` 方法把它们打包成 `StorageDriverExtensions` 返回：

| 字段 | 能力 |
| --- | --- |
| `presigned` | 临时下载 / 直传 URL |
| `list` | 路径列举与流式扫描（面向维护 / 审计任务） |
| `stream_upload` | reader / 本地文件直接写入 |
| `provider_resumable` | provider-native resumable session（如 Microsoft Graph upload session） |
| `local_path` | 暴露本机真实路径给受控外部命令 |
| `native_thumbnail` | 存储侧原生缩略图 |
| `native_media_metadata` | 存储侧原生媒体元数据解析 |
| `multipart` | 对象存储 multipart 编排 |

调用方写法是 `driver.extensions().presigned` 这样的能力查询，拿到 `Option<&dyn Trait>`，`None` 表示当前驱动不支持。

这里曾经有过“每个能力一个 `as_xxx()` 方法”的写法，后来统一收敛成单个 `extensions()`，原因很实际：每加一个能力，核心 trait 和层级里每个 decorator / wrapper 都得跟着加一个转发方法。bundle 之后，装饰器把内部驱动的 `StorageDriverExtensions` 整体透传即可，新能力只需要动 `extensions.rs` 和能力双方的驱动。

`MetricsStorageDriver` 是这个模式最直接的受益者：它的 `extensions()` 先取内层 bundle，只把 `multipart` 替换成带操作级指标的 `MetricsMultipartStorageDriver` 包装，其余能力原样转发。

### 使用边界

- extension trait 表示“能做”，不代表“该用它做所有事”。`ListStorageDriver` 面向的是审计、清理这类维护任务；用户可见的目录树永远走业务数据库和权限模型，不暴露底层对象 key。
- `local_path` 只允许真正落在本机文件系统的驱动实现；远端驱动不许返回下载后的临时路径伪装该能力，否则调用方会误以为可以做零拷贝本地操作。
- 原生缩略图 / 媒体元数据返回 `None` 是正常路径，表示该对象应回退到 AsterDrive 自己的处理流水线。
- `provider_resumable` 只描述 provider 自己的 session 能力，不向 upload service 暴露通用编排协议；它和 S3-compatible multipart 是两条刻意分开的契约（见[上传完成契约矩阵](../design/upload-finalization-contracts.md)）。

## 3. 分享服务

对应代码主要在：

- `src/services/share/mod.rs`
- `src/services/share/management.rs`
- `src/services/share/content.rs`
- `src/services/share/shared.rs`

### 设计目标

分享服务解决的是“把内部资源暴露给匿名或半匿名访问者”这件事，但又不能把内部权限模型直接搬给分享页使用。

所以当前设计刻意把分享拆成两条路径：

- 管理路径：创建、更新、删除、列举分享，走已登录用户 / 团队成员权限
- 公开访问路径：通过 token 读取分享内容，只认分享自身状态，不认原始登录态

这两条路径共用一份 `shares` 数据，但不共用认证前提。

### 分享对象模型

REST 创建分享时使用 `target: { type, id }` 描述目标；服务层会把它映射到持久化表里的单目标模型。一个分享只能指向一种资源：

- 文件分享：`file_id` 有值，`folder_id` 为空
- 文件夹分享：`folder_id` 有值，`file_id` 为空

这不是为了偷懒，而是为了把下载计数、过期时间、密码校验、公开 token 这些状态统一挂在“单个可公开资源”上。

相比“把文件夹下每个子文件都复制一份分享状态”，这种设计更容易保证：

- 状态集中
- 生命周期单一
- 公开 token 稳定
- 计数语义清晰

### 为什么创建分享时要锁资源

`create_share_in_scope()` 在事务里会先锁住目标 file / folder，再检查是否已存在活跃分享。

这是为了防并发下的重复创建。

当前想保证的语义是：

- 同一空间内，同一资源最多只保留一个活跃分享
- 过期分享可以被删除并重新创建

如果不在事务里锁资源，两次并发请求都可能在“还没看到对方新建记录”时通过校验，最后写出两条活跃分享。

### 公开访问为什么不直接信任目标资源

公开访问路径会先加载分享，再反查目标 file / folder，并重新验证几件事：

- 分享是否过期
- 下载次数是否已达上限
- 目标资源是否仍存在
- 目标资源是否仍在分享声明的空间里
- 如果是文件夹分享，子文件 / 子目录是否仍在分享根目录子树内

这层校验不能省，因为分享 token 本身只表达“曾经有人允许公开访问这个资源”，不表达“资源现在一定还有效”。

### 文件夹分享的边界控制

文件夹分享最容易出安全问题的地方不是根目录本身，而是“子资源如何被限定在分享子树里”。

当前设计采用两层约束：

1. 先校验目标 file / folder 与分享本身属于同一工作空间
2. 再用 `verify_folder_in_scope()` 校验它是否在分享根目录的后代树内

这样做的原因是，单靠 `team_id` 或 `user_id` 一致并不能证明它真的属于这个分享范围。

### 密码和计数设计

分享密码不会明文存储，而是按普通认证密码一样做哈希。

公开访问时的几个状态拆分也比较刻意：

- `view_count` 只表示被查看次数
- `download_count` 只表示实际下载次数
- `max_downloads = 0` 表示不限次，而不是“禁止下载”

`max_downloads` 约束的是“取得文件副本”的出口：下载 API 与打包导出按次计数，视频流式播放按首个播放会话计一次。在线预览（转换图、文本预览、以及浏览器内联渲染原件的 preview link）不消耗下载次数——这是有意的产品语义：限额面向批量获取副本的场景，不限制在线查看。

下载计数的增加和回滚在 repo 层有专门原子操作，是因为它需要在高并发公开访问下尽量减少“超限后仍多放出几次下载”的窗口。

### 为什么分享服务不接管原资源生命周期

当前分享服务有意不做“被分享文件的版本快照固定”或“分享时复制出独立只读副本”。

这意味着：

- 分享看到的是当前资源状态
- 如果源资源被移到回收站或超出分享范围，公开访问会失效
- 分享不是归档快照，只是一个受约束的公开入口

这个取舍的优点是实现简单、存储成本低、分享更新即时可见；代价是它天然继承源资源生命周期。

如果未来要引入“不可变分享”或“带版本固定的公开快照”，那会是另一套产品语义，不应该直接塞进现有分享链路。

## 4. 后台任务系统

对应代码主要在：

- `src/services/task/mod.rs`
- `src/services/task/kinds.rs`
- `src/services/task/queue.rs`
- `src/services/task/owner.rs`
- `src/services/task/dispatch/`
- `src/services/task/offline_download/`
- `src/services/task/storage_policy_cleanup.rs`
- `src/services/task/storage_migration.rs`
- `src/services/task/storage_policy_forced_purge.rs`
- `src/services/task/folder_tree.rs`
- `src/services/task/blob_maintenance.rs`
- `src/db/repository/storage_migration_checkpoint_repo.rs`

队列存储、生命周期执行器、claim、lease、重试和保留期由 AsterForge 的 `aster_forge_tasks` 拥有（表 `aster_forge_tasks`）。

### 设计目标

后台任务系统当前承担两类事情：

- 用户可见、可能较耗时的业务任务，例如归档压缩、解压、缩略图生成
- 周期维护任务与 Forge 领域 upkeep 的调度（状态记录在 `aster_forge_scheduled_tasks`）

它不是一个独立的任务服务，也不是外部消息队列，而是产品持久化任务子系统。通用执行机制由 `aster_forge_tasks` 提供，并支持多实例协调。

核心目标是：

- 在单体进程内提供可恢复的异步执行
- 让任务状态可被 API / 管理界面直接查询
- 避免 worker 重启或并发执行时把旧结果回写到新状态上

### 任务类型契约

每种业务任务在所属 service 模块实现 Forge 的 `TaskKind` + `TaskHandler`，声明 `BackgroundTaskKind`、强类型 payload / result 编解码、初始 steps、lane、max attempts 和重试策略以及执行入口。`src/services/task/kinds.rs` 集中做 wire kind 解码并把 handler 对应到 kind，`src/services/task/queue.rs` 组装 lane consumer，`src/services/task/owner.rs` 维护产品 ownership side table。

创建任务应走 typed create helper，不要直接手写 `payload_json` / `result_json`。否则调度、展示层、重试策略和创建路径很容易各自维护一份不一致的 `kind` 分支。

### 为什么 `aster_forge_tasks` 表既是队列也是历史表

Forge 没有额外引入“队列表 + 历史表”双模型，而是让 `aster_forge_tasks` 同时承担：

- 待执行任务队列
- 处理中任务租约状态
- 已完成 / 已失败任务记录
- UI 展示所需的进度、步骤、错误和结果摘要

产品侧只额外维护 `background_task_owners`，按 Forge task id 保存创建者、团队和分享归属，并随任务行级联删除。

这个设计的优点是：

- 状态源单一
- API / Admin 页面不需要跨表拼装
- retry、清理、归档保留期都可以直接基于同一条记录操作

代价是表结构字段会比较重，但对当前单体规模是可接受的。

`aster_forge_tasks.dedupe_key` 是 nullable unique 字段。普通用户任务保持 `NULL`；系统计划任务使用 Forge `scheduled_task_dedupe_key(...)`，确保同一 scheduled firing 最多产生一条历史记录。

### 多实例周期任务协调

周期任务不再由每个进程各自启动本地 timer。`aster_forge_tasks::LeasedScheduledRuntimeConfig` 组合两层数据库协调：

- `aster_forge_runtime_leases`：选出当前 primary scheduler group owner。
- `aster_forge_scheduled_tasks`：保存每个任务的 next run、claim owner 和 claim 过期时间。

runtime lease 降低重复执行概率，scheduled claim 决定某次触发由谁执行，`aster_forge_tasks.dedupe_key` 负责最终写入幂等。三层缺一不可，不能把 lease 当成 exactly-once 保证。

### 认领模型：租约 + fencing token

这套系统最关键的设计点不是“怎么跑任务”，而是“怎么阻止旧 worker 覆盖新 worker 的结果”。

当前做法是：

1. dispatcher 先从数据库挑出可认领任务
2. 认领时原子递增 `processing_token`
3. 之后所有心跳、进度更新、完成写回、失败写回都带上这个 token
4. 只有 token 仍匹配时，这些写操作才会命中

这就是典型的 fencing token 思路。

只要旧 worker 的 token 过期，它后续的数据库写回就应该全部失败，不能再把状态覆写成“成功”或“失败”。

### 为什么还需要 heartbeat 与协作取消

单靠 fencing token 只能阻止旧 worker 回写数据库，不能阻止旧 worker 继续在本地做副作用。

例如压缩 / 解压这种可能跑在 `spawn_blocking` 里的长任务，如果只知道“最终写库会失败”，但业务逻辑继续往临时目录里写文件，依然会产生资源浪费甚至冲突。

因此 worker 侧还有心跳与协作取消：

- 心跳成功会刷新数据库里的 lease 过期时间
- lease 丢失或停止续期时，业务执行上下文会观察到并让执行流协作终止

所以这里有两层保护：

- `processing_token` 防止旧 worker 回写数据库
- worker 侧心跳与 `TaskContext` 的停止检查让旧 worker 尽快停下本地执行

### 执行上下文和关闭语义

业务任务入口接收 Forge 的 `TaskContext`（Drive 的 `TaskHandler` 通过它取得运行时能力）。这个上下文把两件事绑在一起：

- 当前 processing token 对应的 lease / 心跳状态
- 进程 graceful shutdown 的 cancellation token

任务实现和长耗时 helper 应该调用 `context.ensure_active()`、`context.sleep_or_stop()` 或 `context.stop_requested()`。这样无论任务是在普通 async 流程、下载轮询，还是 `spawn_blocking` 里的压缩 / 解压循环中运行，只要服务开始关闭，执行流都能主动停下来。

需要注意，Tokio 不能强行中断已经开始执行的 `spawn_blocking` 闭包。runtime shutdown 的 grace 期只是在等待 worker 协作退出；如果阻塞闭包内部没有周期性检查 `TaskContext`，超过 grace 后 abort 的也只是外层 async handle，已经进入执行中的阻塞工作仍可能继续占用线程直到自然返回。因此压缩、解压、批量复制等阻塞长循环必须在循环内部放置 `context.ensure_active()` 检查点，不能只依赖外层 future 被取消。

进度写库、runtime state（`aster_forge_tasks.state_json`）写库和完成写库都通过 `TaskContext` 完成，不需要单独的 guard 类型。

graceful shutdown 不是业务失败。worker 因 `TaskContext` 收到 shutdown 而退出时，dispatcher 会用当前 processing token 把任务从 `Processing` 释放回 `Retry`，同时清空本次 lease 字段并唤醒 dispatcher。这个释放不会增加 `attempt_count`，也不会写入 `last_error`。如果 token 已经不匹配，释放会被 fencing 条件挡住，旧 worker 不会覆盖新 worker 的状态。

### 心跳和 stale reclaim

dispatcher 会定期续心跳，数据库里同时记录：

- `last_heartbeat_at`
- `lease_expires_at`

这样一来，如果进程崩溃、任务卡死或节点切换，新的 dispatcher 可以把超过 stale 阈值的任务重新认领。

但这里又故意做了一个保守处理：

- 心跳写入偶发失败时，不立即把任务判死
- 只有 lease 真正过期，当前 worker 才自我终止

这是为了避免瞬时数据库抖动把长任务误判成死任务，然后触发双 worker 并跑。

### 重试模型

任务失败后不会无脑重跑，而是基于：

- 当前尝试次数
- 任务种类
- 错误是否可重试

来决定进入：

- `Failed`
- `Retry`
- 或者被新 lease 接手继续处理

也就是说，“失败”在这里不是单一语义，而是带重试预算和 lease 状态的结果。

### 分 lane 调度

dispatcher 不是用一个全局并发池无差别捞所有任务，而是按任务类型分 lane：

- `Archive`：`archive_compress`、`archive_extract`、`archive_preview_generate`，并发上限来自 `background_task_archive_max_concurrency`
- `Thumbnail`：`thumbnail_generate`、`image_preview_generate`、`media_metadata_extract`，并发上限来自 `background_task_thumbnail_max_concurrency`
- `OfflineDownload`：`offline_download`，并发上限来自 `offline_download_max_concurrency`
- `StorageMigration`：`storage_policy_migration`、`storage_policy_forced_purge`，并发上限来自 `background_task_storage_migration_max_concurrency`
- `Fallback`：`storage_policy_temp_cleanup`、`trash_purge_all`、`folder_tree_mutation`、`blob_maintenance`，并发上限来自 `background_task_max_concurrency`

归档预览虽然是只读扫描，但也会触达对象存储和 ZIP 解析，所以和压缩 / 解压共享 archive 并发预算。图片预览生成和媒体元数据解析也会读取原始对象并进行 CPU 解析，因此和缩略图共享 thumbnail lane。

archive 和 thumbnail lane 会在单轮 dispatch 里快速继续捞下一批，避免大量同类任务只靠下一次周期 tick 慢慢推进。OfflineDownload 单独限流，避免慢速外部下载占用归档、缩略图或维护任务预算。StorageMigration lane 独立限流，避免大规模策略迁移占满其他业务 lane。Fallback lane 更保守，避免维护型任务抢走太多资源。

`storage_policy_temp_cleanup` 是强制删除存储策略后的兜底清理任务：当策略下仍有上传 session，且管理员用 `force=true` 删除策略时，服务端会先清理可立即处理的 session；如果还有临时对象或 multipart upload 需要等预签名 URL 自然失效后再删，就会创建这个任务延后处理。

`trash_purge_all` 是用户或团队清空回收站时创建的后台任务。它放在 fallback lane，是因为它主要做数据库批量遍历、文件物理清理和一次最终同步事件发布，不应该占用 archive 或 thumbnail 的专用并发预算。

`blob_maintenance` 是管理员发起的 blob 完整性检查、引用计数修复或孤儿 blob 清理任务。它放在 fallback lane，是因为它属于维护型任务，不应该占用 archive、thumbnail 或 storage migration 的专用并发预算。

`storage_policy_migration` 是管理员发起的跨策略 blob 迁移任务。它单独放进 StorageMigration lane，是因为它会长时间读取源驱动、写入目标驱动、更新 blob 引用，并且需要自己的恢复 checkpoint；如果混进 fallback lane，很容易和清理类任务互相拖慢。

### 为什么计划任务有独立的 catalog

周期性维护和每个 Forge 领域的 upkeep 都在租约调度组里运行，运行状态保存在 Forge 的 `aster_forge_scheduled_tasks` catalog。`statuses` 为每个任务展示一行，包含最近一次摘要、错误码和下次到期时间；`events` 保存状态变化和真正做了事的运行。`system_runtime` 任务 kind 已退役，升级导入不会保留这类历史记录；计划任务状态改由 `aster_forge_scheduled_tasks` 展示，其他历史任务行导入 `aster_forge_tasks`。

### 步骤和结果为什么存 JSON

任务步骤、输入负载、执行结果目前都序列化到 JSON 字段，而不是为每种任务建独立子表。

原因很现实：

- 任务种类还在增加
- 每类任务的步骤结构不同
- UI 需要的是有限的通用展示，而不是关系型深查询

因此当前设计更偏向“持久化状态机快照”，而不是“任务编排系统”。

只要任务种类继续保持有限、结果查询主要面向 UI，这个取舍是划算的。

## 5. 存储策略迁移任务

对应代码主要在：

- `src/api/routes/admin/storage_migrations.rs`
- `src/services/task/storage_migration.rs`
- `src/db/repository/storage_migration_checkpoint_repo.rs`
- `crates/aster_drive_model/src/entities/storage_migration_checkpoint.rs`

这不是“把策略配置从 A 改到 B”，而是把 `file_blobs.policy_id = source_policy_id` 的实际对象内容迁到目标策略，并在数据库里把 blob 指向新的策略和存储路径。

### 为什么需要 dry-run

`POST /admin/storage-migrations/dry-run` 不创建任务，只做预检查和估算：

- 源策略下有多少 blob、总字节数是多少
- 多少 blob 是可按内容 SHA-256 合并判断的，多少是 opaque hash
- 目标策略里已经有多少匹配 hash
- 目标驱动是否支持 stream upload
- 目标驱动是否能完成一次写删探测

这一步解决的是“任务创建前就知道它大概会做什么、目标是否明显不可写”。它不提供最终一致性保证；真正执行时还会重新校验策略更新时间和目标驱动能力。

### 为什么有 checkpoint

迁移任务可能很长，不能只靠 `aster_forge_tasks` 一行记录表示进度。当前实现会在 `storage_migration_checkpoints` 表里为每个迁移任务写一条记录：

- `task_id` 绑定对应后台任务
- `source_policy_id` / `target_policy_id` 固定迁移方向
- `plan_hash` 固定创建时的策略版本和参数
- `stage` 表示准备、迁移、完成阶段
- `last_processed_blob_id` 和各类计数支持恢复后继续往后扫

任务失败或进程退出后，管理员通过 `/admin/storage-migrations/{task_id}/resume` 触发重试，dispatcher 重新认领任务后会基于 checkpoint 继续推进。

### 合并、跳过和失败

迁移单个 blob 时，服务会重新读取最新 blob 记录：

- blob 已经不在源策略下：记为 skipped
- 目标策略下已有相同内容 hash 的 blob：优先合并引用
- 否则从源驱动读取对象，用 stream upload 写入目标驱动，再更新数据库引用
- 单个 blob 失败会推进失败计数，并让任务按重试策略处理

存储迁移不提供源策略删除参数，避免数据移动静默升级成策略删除。`recover_available` 是独立的管理员灾害模式：创建前必须绑定只读 recovery probe，先迁移 `VirtualEmpty`，再逐个验证并复制仍可读对象；源策略始终保留，后续由管理员明确选择普通删除、再次恢复或永久清除。

### 灾害恢复和永久清除

源策略恢复探测位于 `src/storage/read_probe.rs`，只依赖 `StorageDriver`：先校验 metadata，再对非空对象读取有上限的 range，整个操作有统一超时且不执行 `put`、`delete` 或 copy。策略 service 从 stored blob ID 首尾确定性抽样并聚合为 `recoverable`、`partially_recoverable`、`blocked`、`indeterminate` 或 `no_stored_objects`。抽样成功是启动任务的证据，不替代执行阶段的逐对象校验。

灾害恢复继续使用 `storage_policy_migration` task 和现有 checkpoint；`mode`、source probe、policy revision 与 plan hash 固化在 payload。对象缺失时 recovery mode 推进失败计数并继续迁移其他对象，普通迁移仍按原失败/重试语义处理。最终结果记录 remaining blob 数、源策略是否删除以及删除阻塞原因。

永久清除使用独立 `storage_policy_forced_purge` kind，但仍落在统一 `aster_forge_tasks` 表：不可变 impact digest 和选填原因放在 payload，文件游标与累计计数放在 Forge 任务内部状态列 `state_json`，lease 和 `processing_token` 防止旧 worker 覆盖新 worker。任务按 file history 找出任意 revision 引用源策略 blob 的文件，再按 user/team scope 复用 canonical purge 事务，统一处理 revision、share、trash、quota 和事件；所有文件与 revision 引用都清零后才删除 blob 元数据和策略。

普通 force delete 继续尝试严格清理远端 upload 副作用。已确认的灾害清除则调用专用 abandon 路径，只删除该策略的本地 upload session 和临时目录，不访问已经判定失效的数据面；completed session 不属于活动上传，placement target 才是永久清除前必须解除的路由阻塞。

## 6. 管理员文件 / Blob 可观测

对应代码主要在：

- `src/api/routes/admin/files.rs`
- `src/services/files/admin.rs`
- `src/db/repository/file_repo/`

这组接口服务的是管理员排障和迁移前后检查，不是普通文件业务入口。

当前有两条查询线：

- 文件视角：`/admin/files` 和 `/admin/files/{id}`，展示文件记录、当前 blob、版本摘要
- Blob 视角：`/admin/file-blobs` 和 `/admin/file-blobs/{id}`，展示 blob 记录、hash 类型、引用计数、引用它的文件和版本

它们都走 reader 连接，只读，不会触发业务副作用。常见用途是：

- 查某个策略下到底还有哪些 blob
- 查某个 blob 被哪些文件或历史版本引用
- 在存储迁移前后确认 blob 的策略、路径、引用计数变化
- 排查内容 SHA-256 blob 和 opaque blob 在去重 / 迁移中的行为差异

这里的 `hash_kind` 是展示层派生值，不是数据库字段：64 位十六进制字符串视为 `content_sha256`，其他值视为 `opaque`。

## 7. `doctor` / 一致性审计

对应代码主要在：

- `src/cli/commands/doctor/checks/`
- `src/cli/commands/doctor/render.rs`
- `src/cli/commands/doctor/args.rs`
- `src/cli/commands/doctor/report.rs`
- `src/cli/commands/doctor/execute.rs`
- `src/cli/commands/doctor/storage_scan.rs`
- `src/services/ops/integrity.rs`
- `crates/aster_drive_storage/src/traits/driver.rs`

### 设计目标

`doctor` 不是给日常业务路径调用的 service，而是一个偏运维的系统诊断入口。

它要解决的问题是：

- 部署环境是否可用
- 迁移是否完整
- 运行时配置是否能加载
- 存储和数据库之间是否出现了长期漂移

这类问题不适合塞进在线请求里，也不适合完全依赖后台任务默默修，因为运维往往需要一个“可以主动触发、可以拿到结构化报告”的入口。

### 分层设计

`doctor` 的参数、报告模型、检查分组、执行编排和渲染分别位于 `args.rs`、`report.rs`、`checks/`、`execute.rs` 和 `render.rs`；对象扫描适配位于 `storage_scan.rs`。整体入口和跨命令共享边界见[CLI 架构](./cli.md)。`src/services/ops/integrity.rs` 负责真正的数据深度审计和部分修复逻辑。

这种拆法的目的，是把“如何向用户展示检查结果”和“如何计算系统真实状态”分离开。

所以如果你想新增检查项：

- 纯展示和参数逻辑改 CLI 层
- 真正的数据库 / 存储审计逻辑改 integrity service

### 浅检查与深检查

`doctor` 的默认检查偏“环境可运行性”，例如：

- 数据库连接
- migration 状态
- SQLite 搜索加速能力
- runtime config 快照加载
- 公共站点 URL / 邮件 / 预览应用配置
- 存储策略基本可用性

`--deep` 才会进入一致性审计，当前包括：

- `storage_usage`
- `blob_ref_counts`
- `storage_objects`
- `folder_tree`

这样拆的原因是，深检查往往更慢，且可能触达对象存储，不应该成为每次简单巡检的默认成本。

### 为什么一致性审计单独做批量扫描

很多漂移问题无法靠单条业务请求即时发现，比如：

- `account_profiles.storage_used` 和真实文件占用不一致
- `file_blobs.ref_count` 和真实引用数不一致
- 存储里有孤儿对象，但数据库里已经没有记录
- 目录树出现跨工作空间父子关系或环

这些问题的共同特征是：

- 依赖全局视角
- 需要跨表聚合
- 不适合在在线请求里边写边校正

所以 integrity service 的实现整体偏“离线批量核对”，并且会分批扫描大表，避免一次性把全量记录都读进内存。

### `--fix` 的边界

当前 `doctor --deep --fix` 只会自动修两类可以确定性回写的漂移：

- `storage_used`
- `file_blobs.ref_count`

它不会自动修：

- 目录树结构损坏
- 存储里多余或缺失的对象
- 需要人工判断的跨范围问题

这是一个故意保守的边界。

能自动修的前提不是“理论上能改”，而是“修复动作足够确定，不会把原本还能人工排查的数据破坏掉”。

### 为什么对象扫描要走存储驱动抽象

`audit_storage_objects()` 不直接假定底层一定是本地文件系统或某种固定 S3 SDK，而是复用 `driver.extensions().list`（`ListStorageDriver`）暴露出来的遍历能力，大规模扫描走 `scan_paths` 逐条 visitor 回调，不一次性拉全量 key。

这样做有两个好处：

- 审计逻辑不需要知道驱动细节
- 以后新增驱动时，只要实现同样的遍历接口，`doctor` 就能复用

也就是说，`doctor` 的对象审计依赖的是“驱动可枚举”这个可选能力，而不是某个具体存储后端的实现细节；不暴露 `list` 能力的驱动只会被跳过，不影响其他审计项。

### 当前设计的取舍

`doctor` 并不试图做成实时自愈系统。

当前设计更像：

- 一个可以人工触发的结构化巡检入口
- 一个把“环境检查”和“数据漂移审计”聚合起来的运维界面后端
- 一个只对确定性问题做有限自动修复的工具

这意味着它的价值主要在于：

- 上线后首轮体检
- 存储 / 迁移 / 配额异常排查
- 清理任务或手工修复前的事实确认

而不是替代平时的监控、日志和报警。

## 8. 跨数据库迁移 CLI

对应代码主要在：

- `src/cli/commands/database_migration/args.rs`
- `src/cli/commands/database_migration/execute.rs`
- `src/cli/commands/database_migration/model.rs`
- `src/cli/commands/database_migration/plan.rs`
- `src/cli/commands/database_migration/apply/mod.rs`
- `src/cli/commands/database_migration/apply/copy.rs`
- `src/cli/commands/database_migration/apply/convert.rs`
- `src/cli/commands/database_migration/checkpoint.rs`
- `src/cli/commands/database_migration/schema.rs`
- `src/cli/commands/database_migration/verify.rs`
- `src/cli/commands/database_migration/render.rs`
- `src/cli/commands/database_migration/progress.rs`

### 设计目标

`database-migrate` 解决的是“把一个已经运行过的 AsterDrive 实例从一个数据库后端搬到另一个后端”的问题，例如 SQLite 迁到 PostgreSQL，或者 MySQL 迁到 PostgreSQL。

它不是在线业务请求，也不是 SeaORM migration 的替代品。它做的是：

- 连接源库和目标库
- 校验两端数据库后端和 migration 状态
- 在目标库准备 schema
- 按固定表顺序复制业务数据
- 维护断点续传检查点
- 复制后做数量、唯一约束、外键约束校验

### 为什么单独做 CLI

跨库迁移需要长时间持有外部连接、展示进度、处理中断恢复，还需要在真实业务停机窗口内运行。把它塞进 HTTP Admin API 会带来几个不必要的问题：

- HTTP 超时和反向代理限制会干扰长任务
- 失败恢复需要额外设计远程控制面
- 迁移期间本来就不适合让普通业务继续写入

所以当前实现直接做成离线 CLI：命令行负责用户交互和报告，迁移逻辑负责确定性复制与校验。

apply 模式在连接目标库前按服务相同的配置路径（默认 `data/config.toml`，或全局 `--config-file` / `--data-dir`，含 `ASTER__*` 覆盖）加载实例配置，读取 `auth.mfa_secret_key` 和可选的 `auth.legacy_mfa_secret_key` 构造 `MigrationContext`，交给 `Migrator::run` 在目标库迁移中使用，使旧 `mfa_factors` TOTP 导入与在线启动携带同一组密钥。没有现有配置且未设置密钥环境变量时使用无 MFA 密钥的上下文，旧 TOTP 导入保持 fail-closed；`--dry-run` 与 `--verify-only` 不加载配置，也不写入目标库。

### 表复制顺序

迁移不是简单按字母序 dump 表。`copy_table_order()` 先按 Forge 的迁移顺序复制 Forge 自有表，再按 `PRODUCT_TABLE_ORDER` 复制产品表，先复制被依赖的基础表，再复制引用它们的业务表：

- `managed_followers`
- `remote_tunnel_owners`
- `remote_request_nonces`
- `storage_policies`
- `storage_policy_connector_credentials`
- `storage_policy_groups`
- `storage_policy_group_rules`
- `storage_policy_group_rule_targets`
- `follower_enrollment_sessions`
- `account_profiles`
- `storage_policy_authorization_flows`
- `auth_once_states`
- `auth_session_extras`
- `admin_content_accesses`
- `passkeys`
- `mfa_factors`
- `mfa_attempt_budgets`
- `mfa_totp_used_steps`
- `mfa_recovery_codes`
- `mfa_login_flows`
- `mfa_email_codes`
- `mfa_totp_setup_flows`
- `teams`
- `team_members`
- `tags`
- `folders`
- `webdav_accounts`
- `file_blobs`
- `blob_media_metadata`
- `files`
- `file_create_idempotencies`
- `file_revision_histories`
- `file_revisions`
- `file_revision_properties`
- `shares`
- `upload_sessions`
- `upload_session_parts`
- `contact_verification_tokens`
- `external_auth_providers`
- `master_bindings`
- `remote_storage_targets`
- `remote_storage_target_credentials`
- `workspace_activities`
- `background_task_owners`
- `task_resource_publications`
- `folder_tree_operation_members`
- `storage_migration_checkpoints`
- `entity_properties`
- `resource_lock_namespaces`
- `resource_locks`
- `wopi_sessions`

这个顺序必须和外键关系一起维护。新增表时，别只加 migration 和 entity，还要评估它是否应该进入 `PRODUCT_TABLE_ORDER`，以及应该插在哪个位置。

`aster_forge_runtime_leases` 和 `aster_forge_scheduled_tasks` 都参与复制。旧 runtime 不会在目标数据库续租，复制过来的 lease 最多保留到原 `expires_at`，随后由目标 runtime 正常接管；这段短暂 fence 还能避免切库窗口中源、目标 scheduler 同时取得所有权。将两张表纳入复制计划也意味着目标 migration history 即使被错误标记为完整，只要物理表或列缺失，迁移就会明确失败而不是假报可切换。

### 0.5 存储升级中间态

0.5 升级在运行配置和加密密钥可用后，把旧策略列中的明文静态凭据导入独立凭据表。导入成功后会清空 `access_key` / `secret_key` 的旧值，并删除两个 deprecated credential store 中已经转换的行，但 0.5.x 保留旧列、旧表和相关索引。为了让已经不再包含 legacy 字段的 current entity 仍能写入这套兼容 schema，0.5 migration 只给遗留 `driver_type` 增加空默认值，并将 MySQL 上没有 TEXT 默认值的遗留 `options` 放宽为 nullable；这不是物理清理。物理 schema 清理已由 `m20260820_000001_remove_storage_policy_legacy` 实现：先拒绝未转换凭据，再删除旧列、索引、外键和旧凭据表。历史导入步骤继续保留用于升级。

`database-migrate` 在目标完成复制和校验后加载运行配置，并在 migration lock 下执行同一个幂等 importer。这样尚未启动过 0.5.x runtime 的源数据库也能在目标端完成重加密；已经完成 importer 的数据库会得到空迁移报告。复制 MySQL 兼容 schema 时，CLI 会把 nullable 的遗留 `storage_policies.options` 规范化为历史空对象 `{}`，以便写入仍保持 `NOT NULL` 的 SQLite/PostgreSQL 目标。当前 CLI 复制已经完成升级的 schema；`m20261105_000001_remove_expired_storage_compat` 已移除旧 placement item 投影和远端目标扁平列，并要求上传会话持有 profile/revision。旧库应先使用对应旧版本完成导入、排空旧会话并升级。

### 断点续传模型

迁移检查点存在目标库的 `aster_cli_database_migrations` 表里。

这张表不是业务表，而是 CLI 自己的执行状态，用来记录：

- 当前迁移 key
- 当前阶段
- 正在复制的表
- 已复制到的游标 / 批次状态
- 整体执行状态

这样设计的原因很直接：跨库迁移可能因为网络、权限、磁盘、容器重启等原因中断。只要目标库还在，下一次运行可以基于检查点继续，而不是无脑从头拷。

### 模式选择

当前有三种运行模式：

- 默认 apply：准备目标 schema、复制数据、执行校验
- `--dry-run`：只做计划和预检，不写业务数据
- `--verify-only`：只校验已有目标库数据，不执行复制

另外可以用 `ASTER_CLI_PROGRESS` 控制进度输出，用 `ASTER_CLI_COPY_BATCH_SIZE` 调整复制批大小。测试里还保留了 `ASTER_CLI_FAIL_AFTER_BATCHES` 用于模拟中断恢复。

### 校验边界

复制后校验会关注：

- 源表和目标表行数是否一致
- 目标库唯一约束是否存在冲突
- 目标库外键约束是否存在违反
- 自增序列是否需要重置

它不会替你判断业务层面的“是否应该迁移某些历史数据”。这条链路的目标是忠实复制当前数据库状态，而不是做清洗或重构。

## 9. 前端下载协调与右下角传输活动区

对应代码主要在：

- `frontend-panel/src/services/downloadCoordinator.ts`
- `frontend-panel/src/components/files/DownloadCenter.tsx`
- `frontend-panel/src/components/files/UploadAreaHost.tsx`
- `frontend-panel/src/components/layout/BottomRightActivityShell.tsx`
- `frontend-panel/src/stores/frontendConfigStore.ts`

### 下载职责边界

页面只负责收集当前工作空间里的选择，并把文件 / 文件夹 ID 与展示所需的名称、大小交给下载层。页面本地列表可能因为分页、搜索刷新或项目过期而落后于用户选择；如果本地映射数量和请求 ID 数量不一致，页面必须把原始 ID 交给后端 ZIP 下载接口重新解析，不能静默丢掉缺失项后继续下载。

`downloadCoordinator` 负责浏览器内下载的协议细节和生命周期，包括：

- 通过 workspace-aware file service 构造认证下载路径
- 代理流式下载、进度、取消、失败重试和内存回退
- 目录写入能力探测与文件夹递归遍历
- 文件 / 文件夹分页游标推进

分页循环除了检查 `next_*_cursor`，还必须检查当前页是否真的返回项目。后端如果返回空页和陈旧游标，协调器应立即终止，避免重复请求或死循环。

`DownloadCenter` 只负责下载方式选择和任务展示，不直接拼文件下载路径，也不自行决定认证策略。单文件“使用浏览器默认下载”走 coordinator 的统一认证文件下载入口；多选“使用浏览器下载 ZIP”走 batch service 的后端打包流。代理文件、代理 ZIP 和下载到本地目录则由 coordinator 创建可观察的浏览器下载任务。

### 后端能力保持权威

匿名启动接口 `GET /api/v1/public/frontend-config` 的 `downloads` 字段公开登录用户和分享场景的 ZIP 下载开关。前端配置 store 缓存并消费这些字段；开关关闭或启动配置不可用时，前端保守隐藏 ZIP 方式。对应后端端点仍会重新检查运行时配置，因此前端能力判断只是展示逻辑，不替代服务端授权和功能开关校验。

### 统一活动区与布局避让

上传面板和下载中心都通过 `BottomRightActivityPortal` 进入同一个右下角 shell。shell 负责统一宽度、边框、层级和分区，`transferActivityStore` 负责当前展开的是上传还是下载；上传 manager 不保存重复的展开状态。

这个 shell 视觉上固定在右下角，但不能覆盖文件列表最后几行。`BottomRightActivityShell` 用 `ResizeObserver` 测量实际高度并写入 `--bottom-right-activity-shell-height`，文件浏览、搜索、分类、分享和回收站内容区通过统一 padding 常量为它预留空间。新增会显示右下角活动区的页面时，也必须接入同一避让常量，而不是再做一个独立浮层。

## 什么时候应该继续扩展本文

如果某个模块同时满足下面两条，就值得继续加到这份文档里：

- 它已经成为主链路或运维主链路的一部分
- 只看代码签名很难理解它的设计约束和取舍

当前下一批很可能值得补的，是这些方向：

- WebDAV 协议层与数据库锁系统
- WOPI session 与目标解析
- 团队空间模型与成员权限边界
- 运行时配置定义、快照和热更新链路
