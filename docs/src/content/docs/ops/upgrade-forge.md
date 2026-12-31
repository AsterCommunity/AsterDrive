---
description: "升级到 AsterForge 运行时版本：升级前检查清单、配置与密钥变化、账号与会话变化、管理端变化和升级后步骤。"
title: "升级到 AsterForge 运行时"
---

这个版本把账号、会话、第二因子、邀请、外部登录、邮件投递、审计、运行时配置、后台任务和计划任务迁到 AsterForge 的共享表和运行时，并把内部标识迁到 `com.astercosm.drive` 命名空间。首次启动会就地迁移数据库。升级前请读完这一页。

> **AsterForge 依赖。** 这个版本通过 git 提交依赖 AsterForge，等 AsterForge 0.1.0-beta.1 发布后切回 crates.io。这不影响下面的升级步骤。生产实例请只升级到已发布的版本；开发分支的构建只用于测试。

## 升级前

1. **停掉所有实例。** 不支持滚动升级：迁移不可回滚、共享表就地导入，配置同步和存储事件的 Redis 通道、计划任务命名空间和租约标识也都随产品命名空间改变，新旧实例不能同时运行。请安排维护窗口。
2. **备份数据库、对象存储和 `config.toml`。** 升级会修改大量表并删除或重建若干旧表；回滚只能恢复升级前的备份。
3. **确认升级起点。** 本版本从 v0.7.4（最后一个 Forge 迁移前的发布版本）直接原地升级。更早的版本请先升级到 v0.7.4 并确认服务正常，再做这次升级。数据库账号仍然需要 DDL 权限。
4. **检查 MySQL 版本和二进制日志格式。** 在 MySQL 上执行 `SELECT VERSION()`：需要 8.0.19 或更高版本；MariaDB 和 TiDB 会被按名称拒绝为不受支持。开启二进制日志（`log_bin`）时，`binlog_format` 必须是 `ROW` 或 `MIXED`，`STATEMENT` 会在打开连接时被拒绝。`aster_drive doctor` 会报告这些检查。完整说明见 [数据库配置](/reference/config/database/)。
5. **检查 Redis 和限流要求。** 使用 Redis 作为 cache 时，限流器在启动时检查 Redis 版本（需要 5.0 及以上）和驱逐策略：默认要求 `maxmemory 0` 或 `maxmemory-policy noeviction`，否则拒绝启动并指出实际设置；需要继续用可能驱逐 key 的 Redis 时必须显式设置 `[rate_limit].redis_eviction = "accept_eviction_risk"`，此时被驱逐的限流桶最多额外放行 `burst_size` 个请求。`[config_sync]` 的 Redis 不可达时仍按有界退避重连，不阻止启动。
6. **移除 `.env`。** `.env` 不再自动加载。把原来放在 `.env` 里的条目移进 `config.toml` 或服务实际运行环境（systemd `Environment=`、Docker `environment:`）；`ASTER__*` 环境变量继续有效。
7. **按新格式检查 `[logging]`。** `[logging]` 改为 `level`、`targets` 和 `[[logging.outputs]]`（`kind = "console"` / `"file"` / `"log"`），`format`、`file`、`enable_rotation`、`max_backups` 顶层键不再接受。首次启动会自动把旧键改写为对应输出，原文件保留为 `config.toml.bak-*`；通过环境变量设置旧的 `ASTER__LOGGING__*` 键会拒绝启动。旧 → 新写法对照见 [日志配置](/reference/config/logging/#从旧格式迁移)。示例：

   ```toml
   # 旧
   [logging]
   level = "info"
   format = "json"
   file = "/var/log/asterdrive.log"
   enable_rotation = true
   max_backups = 7

   # 新
   [logging]
   level = "info"

   [[logging.outputs]]
   kind = "file"
   path = "/var/log/asterdrive.log"
   format = "json"
   rotation = "daily"
   retention = 7
   ```

   另外：日志文件打不开、`RUST_LOG` 无效或已安装订阅器现在会拒绝启动（以前只警告）；`RUST_LOG` 只接受 `target=level`，不支持 span/字段过滤或正则。
8. **删除 `[config_sync].topic` 和 `ASTER__CONFIG_SYNC__TOPIC`。** reload 和 Storage SSE 通道都由产品命名空间 `com.astercosm.drive` 和 `config_sync.endpoint` 中的 Redis 数据库号派生：reload 的 topic 为 `com.astercosm.drive.config_reload`，Redis channel 为 `com:astercosm:drive:config_reload:db<N>`；Storage SSE 的 topic 为 `com.astercosm.drive.storage_events`，Redis channel 为 `com:astercosm:drive:storage_events:db<N>`。配置文件里的旧 `topic` 会在启动时自动删除并保留 `config.toml.bak-*`；环境变量设置它会拒绝启动。仓库内的 Helm chart、Kustomize base 不再注入该变量。两个部署共用同一个 Redis 时，改用不同的数据库号区分。见 [配置同步](/reference/config/config-sync/#通道怎么派生)。
9. **检查 `network_trust.trusted_proxies`。** 无效条目（包括前后带空白）现在会拒绝启动并指出第几条无效，不再只是跳过并警告。未写 `trusted_proxies` 的配置现在默认使用 `["private"]`（RFC 1918、`100.64.0.0/10`、`fc00::/7`，不含 loopback），显式写 `[]` 仍然谁都不信；原来由旧模板写出的 `trusted_proxies = []` 会保持不信任。反向代理或 CDN 后面要列出从 AsterDrive 看到的整条代理链（loopback 代理补 `127.0.0.1`/`::1`，CDN 另列 CDN 网段）；共享内网中不可信对端能直连监听端口时建议写 `[]` 或只列自己的代理地址。对端不在列表里却携带转发头时，每个进程会记录一条 `WARN` 提示漏了代理跳。配置方法见 [反向代理 — trusted proxies 与 CDN](/deploy/reverse-proxy/#trusted-proxies-与-cdn)。
10. **检查主密钥和存储凭据加密密钥。** `auth.mfa_secret_key` 和 `auth.storage_credential_secret_key` 现在按 Forge 主密钥规则校验：**32 到 1024 个可打印 ASCII 字符，首尾不能有空白，至少 8 个不同字符**。不满足的密钥会拒绝启动并指出问题，不会自动修剪。
    - storage credential 密钥：旧版本加密前会先去掉首尾空白，所以如果配置里的值带了空白，删掉空白即可保持已有存储凭据可解密。
    - MFA 密钥：旧版本既不修剪也没有长度检查。用带空白或过短密钥封存的旧 MFA 密文无法用新的封装器打开，需要按迁移步骤保留旧密钥完成转换，否则受影响的用户必须重新绑定 MFA。升级时如果存在旧 MFA 密文而缺少可用的旧密钥，启动会拒绝并指出需要处理的数量（不输出密钥）。
    - 首次启动会把缺失的密钥生成并写回 `config.toml`（权限 `0600`，不写回环境变量提供的值）。使用同一个数据库的所有实例必须使用同一组密钥；主密钥丢失后，已存的 MFA 密钥、外部认证 provider client secret 和存储凭据无法解密，需要用户重新绑定 MFA、管理员重新填写 provider Secret 和存储凭据。升级后请把 `config.toml` 和数据库一起备份。
11. **检查密钥是否还是示例值。** `auth.jwt_secret`、`auth.share_cookie_secret`、`auth.direct_link_secret`、`auth.mfa_secret_key`、`auth.storage_credential_secret_key`、`auth.webdav_auth_cache_secret` 和 `deployment.internal_proxy_secret`（包括通过对应 `ASTER__*` 环境变量设置的值）如果仍是示例文件、文档或部署清单中出现过的示例值，启动会被拒绝并指出键名和环境变量名。删除这些值（或取消设置环境变量）后，首次启动会生成随机值并写回 `config.toml`；多实例部署要让所有实例使用同一组值。替换密封已存数据的 MFA/存储凭据密钥前请按变更路径处理。
12. **检查已保存的运行时设置。** 运行时设置改为带类型的 `ConfigKey` 声明；已存值无法解析、超过类型范围或超过 65,535 字节时，启动会拒绝并指出键名（旧版本会静默使用默认值或保留）。升级前运行 `aster_drive doctor` 查看报告并先修正有问题的键。部分没有 Forge 对应实现的设置会被移除或换算为新形式。
13. **检查旧账号数据。** 迁移账号前会先检查 `users` 表并列出所有无法导入的记录，不做任何修改就拒绝升级：用户名无法解析或与另一账号规范化后冲突（只差大小写时，id 较小的账号保留名字，另一个被拒绝）、邮箱无法解析或规范化后冲突、状态不是 `active`/`disabled`、`session_version` 小于 1 或等于最大值。按提示修正后重新启动即可。账号密码哈希原样保留；旧密码哈希会在下次登录时自动升级。

## 用户可见的变化

- **所有人需要重新登录。** 会话改由 Forge 管理，账号导入会推进会话版本，升级前发出的浏览器会话和 Bearer 令牌全部失效。Cookie 名称改为带前缀的 `<prefix>-access`、`<prefix>-refresh` 和 `<prefix>-csrf`（HTTPS 下带 `__Host-`），refresh Cookie 挂在 `Path=/`；旧的 Cookie 不再被读取。面板和 API 客户端都要重新登录。
- **旧的邮件链接和验证全部失效。** 升级时未使用的激活、密码重置、邮箱更换验证码会被删除，旧的外部登录流程表（包含未完成的外部登录邮箱验证）会整表删除；待确认的邮箱更换被清除。受影响的用户重新发起即可。已使用的链接记录保留。
- **尚未接受的邀请在升级时作废。** 待处理邀请会被删除，旧的 `user_invitations` 历史表也会在升级迁移中整体删除（已接受、已撤销和已过期的旧记录不再保留），管理员需要重新发送。
- **邀请只通过邮件发送。** 邀请链接只发到受邀地址，管理后台不再显示可复制的链接；接受邀请创建的账号地址直接视为已证明。默认有效期为 72 小时（3 天），同一地址每分钟最多 1 封、每天最多 5 封邀请邮件。未配置邮件发送或未配置公开站点地址时，发邀请会被拒绝。
- **邮件中的链接需要公开站点地址。** 激活、重置、邮箱更换、邀请和外部登录邮箱验证链接指向已配置的公开站点地址，密钥在 URL 片段里（`#token=…`），页面读取片段后用 `POST` 提交。未配置公开站点地址时，这些流程返回配置错误（`config.public_site_url_required`）。
- **激活需要密码。** 激活链接打开的页面要求输入账号密码，然后直接登录。
- **注册不暴露已占用的邮箱。** 开启激活时，用已有账号的邮箱注册，回答和其他注册一样是“请查收邮件”；该地址的主人会收到一封提醒而不是激活链接。关闭激活时，已占用的用户名或邮箱会直接提示。
- **新密码有字符和长度限制。** 新设置或重置的密码必须是 8 到 128 个可打印 ASCII 字符；非 ASCII 字符和超长密码会被拒绝。已存密码仍可登录。
- **重置密码后会登录并进入访问检查。** 如果邮箱从未确认过，重置还会移除账号的通行密钥、关联登录和需要认证的凭据；重置页会在设置新密码前说明。完成检查后，该账号的其他所有会话结束，当前会话继续。
- **确认邮箱更换需要已登录的会话。** 链接打开的页面会先要求登录，再确认；管理员修改账号邮箱时会丢弃待确认的更换及其链接。
- **登录设备列表只显示有效会话。** 已退出和已过期的会话不再出现。
- **登录拒绝只有一种回答。** 密码错误、账号不存在、账号被禁用或等待激活都回答“凭据无效”。
- **未配置邮件发送时，不再提供只能靠邮件完成的操作。** 在 SMTP 主机、发件地址和公开站点地址都配置好之前，登录页没有“忘记密码”链接，重置密码页会说明无法通过邮件重置（请联系管理员设置临时密码），账号设置中也不提供更换邮箱。
- **注册后未在激活窗口内激活的账号会被删除。** 只适用于本版本之后注册的账号；升级导入的待激活账号会保留，直到被激活、重置或被管理员直接打开。

## 管理员可见的变化

- **只能靠邮件工作的设置需要先配置邮件发送和公开站点地址。** 在配置好邮件发送和公开站点地址之前，开启注册激活或邮箱登录验证码会被拒绝；清空这些配置时若相关开关开启也会被拒绝，错误会指出需要先修改的项。
- **第一个账号不再特殊。** 管理员之间可以互相管理；只有最后一个活跃管理员不能被禁用、降级或删除。
- **管理员改账号是一个整体。** 状态、邮箱证明状态、密码、必须改密、会话、MFA 重置等账号字段通过 Forge 管理流程一次提交，要么全部生效要么都不生效，每次变更各记一条审计。修改账号时可以免除已要求的改密。
- **删除用户是两步。** 账号的会话、通行密钥和关联登录立即结束，名字立即释放；随后由后台任务（账号清理，任务类型 `com.astercosm.forge.auth.account_purge`）分批清理该账号的文件、分享、WebDAV 账号等数据。强制删除接口返回时清理尚未完成，不再立即给出各项删除计数；清理结果写入日志。
- **外部登录：** 不再按邮箱自动关联账号，邮箱已被占用时提示先登录再关联；provider 表移除 `require_email_verified` 与 `auto_link_verified_email_enabled`，新增 `authoritative_domains` 与 `trusted_tenant` 列及其管理 API 字段；提供方回调统一走公开站点地址下的同一个回调地址，外部登录的临时 Cookie 改由 Forge 管理；已保存的选项损坏的外部登录提供方会在登录时失败直到管理员重新保存该提供方的选项；已有 provider 的明文 `client_secret` 会在首次启动时用 `auth.mfa_secret_key` 加密迁入 `sealed_client_secret` 并删除明文列（缺少该密钥会拒绝升级，迁移不可回滚，备份 `config.toml`），未配置邮件投递时关闭自动创建的外部登录 provider 会在首次登录直接创建已证明邮箱的账号，未证明邮箱仍被拒绝；删除 provider 会在锁住会话的事务内重新确认管理员角色。
- **永久性投递失败不再重试。** SMTP 服务器永久拒收的邮件（除认证失败外的 5xx 回复）或收件人地址无法解析的邮件，在第一次尝试时即判为失败，不再重试到次数耗尽。
- **后台任务改由 Forge 任务队列运行。** 现有的 `background_tasks` 记录会保留 id、状态、重试、步骤、结果和时间导入；任务类型名和车道不变。不属于可派发任务的历史 `system_runtime` 记录不会导入，计划任务执行结果改由 Forge 的计划任务状态展示。个人、团队和管理端的任务列表、重试、取消接口继续可用。
- **清理改由 Forge 计划任务负责。** 审计日志、邮件 outbox、账号流程（过期会话、待确认登录、过期链接和验证码、允许名额、未激活注册、清理重试）、外部登录临时流程和任务队列的清理改由 Forge 调度，每个间隔在集群内只运行一次，并报告 `Worked` / `Idle` / `Failed`。后台设置里新增或调整了这些清理的间隔与保留时间：`maintenance_cleanup_interval_secs`（60 秒到一天，默认 3600）、`audit_log_retention_days`（默认 90）、`mail_outbox_retention_days`（默认 30）、`task_retention_days`（默认 1），保留期设为 0 表示永久保留；已结束的邮件 outbox 行现在会按保留设置清理。
- **清理任务和运行租约使用新命名空间。** 计划任务命名空间和运行租约改为 `com.astercosm.drive` 下的反向域名；存储的策略、租约和配置同步、存储事件通道一并改变，所以必须停掉旧实例后整体升级。
- **列表接口改为 cursor 分页。** 文件夹列表的目录侧、回收站目录侧、分享、标签、团队、配置、WebDAV 账号、邀请、远程节点，以及管理端的用户、团队、成员、策略、分享、任务、锁、审计日志、文件和 blob 列表都改为 cursor（keyset）分页：使用 cursor 和 limit，不再接受 offset，响应保留 `total` 并提供 `next_cursor`。管理后台表格翻页也相应改为上一页/下一页。OpenAPI 和生成的 TypeScript SDK 已同步更新，调用旧 offset 参数的自定义客户端需要迁移。审计日志列表的 `after_value` 游标改为 Forge 的游标 JSON（对外仍是不透明字符串）；旧版本返回的审计游标会被拒绝，需要从第一页重新请求。
- **审计导出格式有变化。** 审计 CSV 导出的换行改为 CRLF（RFC 4180）；公式中和覆盖每个文本单元格，除 `= + - @`、Tab、CR 外还覆盖 LF、全角 `＝＋－＠` 以及前导空白之后的这些字符；行总数和 id 上限在同一次快照里读取。
- **日志字段有变化。** 请求 span 记录匹配到的 `route`（未匹配为 `"unmatched"`）而不是原始 `path`；其他 `path` 字段改为 `temp_path`、`temp_dir` 或 `config_file`；`task.name` 改为 `task`；JSON 日志记录错误对象时增加 `<field>.sources` 来源链。依赖这些字段的日志查询和仪表盘需要调整。
- **数据库错误不再在响应中暴露驱动文本。**
- **运行时设置校验更严格。** 无效的已存设置会拒绝启动并指出键名；运行时设置只接受注册表生成的键值。存储凭据的解密或读取错误按结构化错误处理。
- **自定义构建和运维脚本。** 数据库驱动通过 `aster_forge_db_migration` 的 `sqlite` / `postgres` / `mysql` feature 在编译期选择；配置了未编译后端的数据库 URL 会在加载配置时被拒绝（`DbError::BackendNotCompiled`）；SQLite 3.35 以下被拒绝；需要 TLS 的配置在未编译 TLS 后端的构建中会被拒绝（`TlsNotCompiled`）。旧数据库连接现在以 READ COMMITTED 运行写事务，MySQL 不再依赖 REPEATABLE READ 的快照和间隙锁。

## 升级后

- 以管理员身份重新登录，检查 `管理 -> 系统设置` 和 `管理 -> 用户`：重点确认账号、策略组绑定和各项清理保留设置。
- 重新发送尚未被接受的邀请（它们已作废）。
- 通知用户重新登录，并让需要激活、重置密码或更换邮箱的用户重新发起流程。
- 把包含新密钥的 `config.toml` 和数据库一起备份。
- 如果配置过 `public_site_url` 为空，先填上公开站点地址；在此之前邮件流程会返回配置错误。
- 运行 `aster_drive doctor` 确认数据库检查、配置检查和存储检查通过；如果使用 MySQL，确认版本与 `binlog_format` 检查通过。
- 自定义 API 客户端按 cursor 分页和新的会话 Cookie 调整。
