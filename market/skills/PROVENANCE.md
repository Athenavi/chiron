# 来源与许可证

本目录汇集两个来源的内置技能，各自保留上游许可证与版权声明。

## 一、obra/superpowers

- 仓库：<https://github.com/obra/superpowers>
- 来源提交：`67f513f3468ad2f7dd2d05ed95ce70fce3156e1d`（2026-07-05）
- 上游路径：`skills/<name>/`
- 许可证：MIT，全文见同目录 [LICENSE](LICENSE)

| 本地目录 | 上游目录 | 状态 |
|---|---|---|
| `requesting-code-review/` | `skills/requesting-code-review/` | 一致 |
| `systematic-debugging/` | `skills/systematic-debugging/` | `SKILL.md` 本地修改；其余一致 |
| `test-driven-development/` | `skills/test-driven-development/` | 一致 |
| `writing-plans/` | `skills/writing-plans/` | 一致 |

`systematic-debugging/SKILL.md` 的本地修改只调整了“验证完成”引用的位置，并补充
Related skills 与 Real-World Impact 两节；没有改变上游的实质流程。

## 二、DietrichGebert/ponytail

- 仓库：<https://github.com/DietrichGebert/ponytail>
- 来源提交：`ebd8654c2c627f721eb8f9c0d1bd4090a29f9e10`（2026-11-22）
- 上游路径：`skills/<name>/`
- 许可证：MIT，版权 DietrichGebert，全文见同目录 [LICENSE-ponytail](LICENSE-ponytail)

| 本地目录 | 上游目录 | 状态 |
|---|---|---|
| `ponytail/` | `skills/ponytail/` | 一致 |
| `ponytail-audit/` | `skills/ponytail-audit/` | 一致 |
| `ponytail-debt/` | `skills/ponytail-debt/` | 一致 |
| `ponytail-gain/` | `skills/ponytail-gain/` | 一致 |
| `ponytail-help/` | `skills/ponytail-help/` | 一致 |
| `ponytail-review/` | `skills/ponytail-review/` | 一致 |

只搬运了 `skills/` 下的 `SKILL.md`。上游的 `hooks/`（等级状态机、statusline、subagent
注入）与 `commands/`（各编辑器插件的斜杠命令定义）依赖具体宿主的插件机制，Chiron 不使用，
故未引入 —— 六个技能本身是纯文档，不依赖这些 hook 即可工作。

各目录里的 `.skill.json` **不是上游文件**，是本机的元数据旁挂（`auto_inject` 等开关，
见 `python-engine/app/skill/store.py` 的 `META_FILE`）。`ponytail-audit` / `-debt` /
`-gain` / `-help` / `-review` 是一次性命令，标了 `auto_inject: false`：不进每轮 system
上下文，但仍在技能列表与 `/skills/<name>/SKILL.md` 里按需可见可读。升级上游时不要
覆盖或删除这些文件。

上游 frontmatter 使用 YAML 折叠块 `description: >` 写多行描述。Chiron 的 frontmatter
解析器（`python-engine/app/skill/skillmd.py`）已支持 `>` / `|` 块标量，因此这些文件可
**字节级原样保留**，升级上游时直接整文件替换即可。

## 文件对应关系

逐文件比较方式：把本地文件与 `git show <commit>:skills/<path>` 的输出统一去掉 CRLF
后做字节比较。除上表标为“本地修改”的文件外，其余文件与来源提交完全一致。

## 分发要求

分发本目录内容时保留本文件与两份 LICENSE，不要移除上游版权声明。新增或替换技能时
先更新本文件中的来源提交与对应关系。
