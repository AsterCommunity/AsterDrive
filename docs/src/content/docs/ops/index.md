---
description: "AsterDrive 运维分区首页：按上线生命周期组织首次启动检查、生产上线验收、监控、容量、备份、升级、故障排查和运维 CLI。"
title: "运维概览"
---

:::tip[这一分区讲什么]
部署解决"怎么跑起来"，这一分区解决**跑起来之后**：启动后验什么、上线前查什么、平时看什么指标、怎么备份升级、出问题去哪查。
:::

## 按生命周期走

| 阶段 | 页面 |
| --- | --- |
| 第一次启动后 | [首次启动检查](/ops/first-check/) |
| 正式上线前 | [生产上线检查清单](/ops/launch-checklist/) |
| 日常观测 | [监控与 Grafana](/ops/monitoring/)、[容量规划参考](/ops/capacity/) |
| 数据安全 | [备份与恢复](/ops/backup/) |
| 版本变更 | [升级与版本迁移](/ops/upgrade/) / [升级到 AsterForge 运行时](/ops/upgrade-forge/) |
| 出问题了 | [故障排查](/ops/troubleshooting/) |
| 命令行操作 | [运维 CLI](/ops/cli/)：doctor、离线配置、节点 enroll、跨数据库迁移 |

## 什么时候该压测

改存储后端、调后台任务并发、评估版本回归时，用仓库自带的 k6 基准在自己的环境跑一轮：[性能基准与压测](/ops/capacity/benchmarking/)。容量估算需要的实测输入（p95、吞吐、内存占用）也从这里来。
