# OrbStack 本地验收 Overlay

这个 overlay 只用于单节点 OrbStack Kubernetes smoke test，不是生产部署模板。它会：

- 把头像 PVC 从 `ReadWriteMany` 降为单节点可用的 `ReadWriteOnce`
- 创建使用 `emptyDir` 的临时 PostgreSQL 18、Redis 7.4 和 RustFS S3-compatible 存储
- 生成固定测试 Secret（这些固定值已列入启动拒绝列表；需要实际启动时请先把 `kustomization.yaml` 里的 secretGenerator 值替换为 `openssl rand -hex 32` 生成的随机值）
- 使用本地镜像 `asterdrive:issue-399`，并设置 `imagePullPolicy: Never`

先在仓库根目录构建当前分支镜像，再应用 overlay：

```bash
docker build -t asterdrive:issue-399 .
kubectl -n asterdrive scale statefulset/asterdrive --replicas=0
kubectl -n asterdrive delete pvc asterdrive-avatars
kubectl apply -k deploy/kubernetes/overlays/orbstack
kubectl -n asterdrive rollout status deployment/postgres-local
kubectl -n asterdrive rollout status deployment/redis-local
kubectl -n asterdrive rollout status deployment/rustfs-local
kubectl -n asterdrive rollout status statefulset/asterdrive
```

全新 cluster 数据库没有默认存储策略。两个 Primary 正常启动后，`/health` 和 `/health/ready` 都应返回 `200`，readiness 响应状态先为 `needs_admin`。通过 `asterdrive` Service 完成管理员 setup 后状态变为 `needs_storage`；在临时 RustFS 中创建 bucket，并创建指向 `http://rustfs:9000` 的默认 S3-compatible 策略后，首个管理员会自动回填到新建的默认策略组，两个 Primary 的状态随后都应变为 `ready`。

清理时删除整个 namespace：

```bash
kubectl delete namespace asterdrive
```
