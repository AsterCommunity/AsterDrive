# 属性 API

属性接口用于给文件或文件夹挂载自定义键值对。

以下路径都相对于 `/api/v1`，且都需要认证。

## 接口列表

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/properties/{entity_type}/{entity_id}` | 列出实体属性 |
| `PUT` | `/properties/{entity_type}/{entity_id}` | 新增或更新属性 |
| `DELETE` | `/properties/{entity_type}/{entity_id}/{namespace}/{name}` | 删除属性 |

其中 `entity_type` 只能是：

- `file`
- `folder`

## `GET /properties/{entity_type}/{entity_id}`

返回该实体的全部属性数组。

## `PUT /properties/{entity_type}/{entity_id}`

请求体：

```json
{
  "namespace": "custom",
  "name": "color",
  "value": "blue"
}
```

`value` 可以为 `null`。

`namespace` 和 `name` 还会按 XML 1.0 名称规则校验（WebDAV 会把自定义属性写成 XML 元素）：`name` 必须是合法的 XML local name（不能含空格，也不能以数字开头），非空 `namespace` 必须是合法的 XML namespace name；不合法时返回 `400`，错误消息分别指出是 `namespace` 还是 `name` 的问题。空 `namespace` 保持允许（WebDAV 允许没有命名空间的属性）。

## `DELETE /properties/{entity_type}/{entity_id}/{namespace}/{name}`

删除指定属性。

## 只读命名空间

当前实现禁止通过 REST 改写 `DAV:` 命名空间和任何以 `system.` 开头的系统命名空间。

也就是说：

- `namespace = "DAV:"` 或 `system.` 前缀不能 `PUT`
- `namespace = "DAV:"` 或 `system.` 前缀不能 `DELETE`

这是为了避免 REST 接口破坏 WebDAV 协议属性和系统内部属性；列表接口也会过滤这些命名空间。
