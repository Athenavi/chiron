# 治理规则

Chiron 目前处于**个人项目向社区项目过渡**的阶段。本文件把角色、决策方式与晋升路径
写清楚，避免“谁是核心成员”“这个 PR 谁说了算”依赖默契。

治理的目标不是增加流程，而是让**规则先于权力**：任何人在相同规则下都能预期一个
提案会如何被处理。规则本身可以改，但必须按本文件的方式改。

## 1. 角色

| 角色 | 权限与职责 | 如何获得 |
|---|---|---|
| **Contributor（贡献者）** | 提交 Issue/PR、参与讨论、认领 `good first issue` | 任何人 |
| **Reviewer（审阅者）** | 对指定模块的 PR 做代码/设计审查；复现 bug；给出边界判断 | Maintainer 提名 + 现有 Maintainer lazy consensus |
| **Maintainer（维护者）** | 合并 PR、管理 Issue/标签、处理安全报告、参与版本发布与路线图 | 现有 Maintainer 提名 + 正式投票 |
| **BDFL（过渡角色）** | 治理争议的最终上诉法院；不替代日常 lazy consensus | 项目发起人，按 §5 自动退出 |

角色是**责任**，不是头衔。Reviewer/Maintainer 不因角色获得代码所有权；任何模块都
可以由任何贡献者提交 PR，最终按 §2 的规则评审。

### 1.1 模块审阅范围

Reviewer 可以只负责一个模块（例如 `internal/api`、`python-engine/app/agent`、
`frontend-vue/src/components/workbench`）。模块边界以 [架构说明](docs/architecture.md)
为准；跨模块 PR 至少需要相关模块各 1 名 Reviewer，或 1 名 Maintainer 代为确认。

## 2. 日常技术决策：lazy consensus

适用于：bug 修复、测试、文档、局部重构、非破坏性的功能增量。

1. PR 发出后进入 **72 小时** 的评论期。
2. 至少 **1 名 Reviewer** 批准（没有对应 Reviewer 时由 Maintainer 代行）。
3. 评论期内没有 Maintainer/Reviewer 给出**带理由的反对**。
4. CI 绿、无未解决的阻塞评论，Maintainer 即可合并。

反对必须是可执行的：指出具体文件/行为、风险、期望的替代方案。单纯的“我不喜欢”
不构成阻塞；如果反对无法在 72 小时内收敛，升级到 §3。

**紧急修复**（安全漏洞、数据损坏、CI 全红）可以缩短评论期，但必须在 PR 中写明原因，
并在合并后 24 小时内补一条说明。

## 3. 治理层决策：正式投票

适用于：

- 修改 LICENSE 或治理文件；
- 任免 Maintainer / Reviewer；
- 项目拆分、仓库迁移、商标/基金会归属；
- 破坏性变更（移除公开 API、改变默认安全边界、不可逆数据迁移）；
- BDFL 行使最终否决，或提前退出 BDFL 角色。

投票规则：

- **投票权**：现任 Maintainer。Reviewer 可参与讨论但无投票权。
- **发起**：任一 Maintainer 在 Issue/PR 中提出，写明选项、影响与截止时间。
- **期限**：至少 **7 天**（紧急安全事项可缩短到 48 小时，需在提案中说明）。
- **通过**：赞成票 **> 50%** 的**有效票**，且至少有 **2 名** Maintainer 参与；
  Maintainer 少于 2 人时由 BDFL 决定并记录理由。
- **弃权**：不计入有效票；但必须在结果中记录弃权人数。
- **回避**：当事人（被任免者、利益相关者）不参与投票；由其余 Maintainer 决定。
- **记录**：投票结果、反对理由与后续动作必须留在 Issue/PR 中，作为治理记录。

## 4. Maintainer 的提名与退出

### 4.1 提名

任一现任 Maintainer 可以提名新的 Maintainer，附：

- 候选人的持续贡献记录（代码/文档/评审/社区均可）；
- 熟悉的子系统与能承担的职责；
- 未来 3 个月的可用时间预期。

按 §3 投票通过后，在 `MAINTAINERS.md`（或本文件 §6）更新名单，并赋予仓库权限。
GitHub 权限应通过 Team 管理，不直接给个人写权限。

### 4.2 退出

- **主动退出**：随时可以转为 Emeritus Maintainer，保留署名与历史权限记录。
- **不活跃**：连续 6 个月无实质贡献且无法联系，由 Maintainer 投票转为 Emeritus；
  不视为惩罚，回归后可重新提名。
- **行为准则违规**：按 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) 处理；严重违规可直接
  移除权限，不需要经过常规投票。

## 5. BDFL 与 sunset clause

项目发起人 `@Athenavi` 在过渡期担任 BDFL，用于：

- 在 lazy consensus 无法收敛时做最终决定；
- 在 Maintainer 不足 2 人时处理治理投票；
- 保障 LICENSE、安全边界与项目方向不被单次 PR 意外改变。

**BDFL 不是永久角色。满足以下任一条件时自动退出：**

1. 现任 Maintainer 达到 **5 人**；或
2. 首个公开版本发布满 **12 个月**。

退出后：

- BDFL 转为普通 Maintainer，不再拥有最终否决权；
- 治理决策完全按 §3 的投票规则；
- 本条款的修改需要 **2/3** 现任 Maintainer 赞成，且不得被用于延长 BDFL 任期。

如果 BDFL 因故无法履职，由现任 Maintainer 按 §3 选出临时召集人，直至 sunset 条件满足。

## 6. 当前成员

| 角色         | 成员          | 说明               |
|------------|-------------|------------------|
| BDFL（过渡）   | `@Athenavi` | 按 §5 自动退出        |
| Maintainer | `@Athenavi` | 初始维护者；新提名按 §4 进行 |
| Reviewer   | 暂无          | 欢迎从持续贡献者中提名      |

名单以本节为准；GitHub Team 权限应与本表保持一致。新增/移除成员时，同一个 PR 更新
本表与 Team。

## 7. 行为准则与安全

- 社区互动按 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) 执行；违规由 Maintainer 处理，
  当事人回避。
- 安全漏洞按 [SECURITY.md](SECURITY.md) 私密报告；不要在公开 Issue 中披露细节。
- 涉及用户数据、凭据、沙箱边界的变更，必须有一名 Maintainer 明确批准后才能合并。

## 8. 修改治理

修改本文件按 §3 正式投票，需 **2/3** 赞成。修改必须说明：改了什么、为什么、对现有
角色/权限的影响、生效时间。投票通过后立即生效，并在 Release 说明中记录。

## 9. 异步优先

项目不设强制例会。所有决策尽量在 GitHub Issue/PR/Discussions 中留下可检索的记录；
实时讨论（语音/视频）如果有结论，必须回写到对应 Issue，否则不构成治理记录。
