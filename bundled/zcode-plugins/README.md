# Bundled ZCode plugins

这里是随 Chiron 发布的 ZCode 官方插件包（只读 vendor 副本），由
`python-engine/app/plugins/zcode_packages.py` 解析。

## 当前内置

| 插件 | 版本 | 许可证 | 内容 |
|---|---|---|---|
| `visualize` | 0.1.2 | Apache-2.0 | 交互图表 / 解释 / 设计预览技能 |
| `design` | 0.8.0 | Apache-2.0 | Web/App 原型、HTML 演示稿技能与模板 |
| `skill-creator` | 0.1.0 | MIT | 技能创建、编辑与迭代技能 |
| `browser-use` | 0.5.3 | MIT | 浏览器自动化技能，适配 Chiron 的 Playwright `browser_*` 工具 |
| `computer-use` | 0.6.6 | Apache-2.0 | Windows 桌面控制技能，适配 Chiron 的 UIA `computer_*` 工具 |

`pdf` / `documents` / `presentations` / `spreadsheets` 已在 manifest 中登记为
`license_status: "blocked"`：上游 skill frontmatter 写的是 **Proprietary**，而
`LICENSE.txt` 写的是 Apache-2.0。确认授权前**不 vendor 内容、不加载技能**。

`zcode-guide`、`plugin-creator`、`android-emulator`、`ios-simulator`、
`image-search`、`zcode-site`、`restore-legacy-sessions` 不在首批范围。

## 目录约定

```
bundled/zcode-plugins/
  manifest.json              # 版本、许可证、sha256、license_status、blocked_reason
  <name>/<version>/
    .zcode-plugin/plugin.json
    skills/
    LICENSE / NOTICE / THIRD_PARTY_NOTICES*
```

- 原样保留上游文件；不修改 `dist/` 或 skills 内容。
- `manifest.json` 的 `sha256` 是整包目录树哈希（相对路径 + 文件字节，排序后 SHA256）。
  校验失败时加载器 fail-closed，技能不会出现。
- 运行时**不**从网络自动更新；升级随 Chiron 发布，修改 manifest + 重新 vendor 后提交。

## 更新流程

1. 从 ZCode 官方插件缓存/发布包取目标版本；
2. 覆盖 `bundled/zcode-plugins/<name>/<version>/`，保留上游 `LICENSE`/NOTICE；
3. 更新 `manifest.json` 的 `version` / `skills` / `license` / `sha256`；
4. 跑 `python -m pytest python-engine/tests/test_zcode_packages.py`；
5. 更新根目录 `THIRD_PARTY_NOTICES.md`（如有新增第三方资产）。

## 许可证

各包根目录的 `LICENSE` 与 `skills/*/LICENSE*` 必须随发行物保留。`visualize` 的
`assets/vendor/`、`design` 的 `design-resources/` 内含各自许可证，见对应目录下的
`LICENSE.md` / `LICENSE-*`。
