package market

import "errors"

// ErrPluginBlocked 表示插件包的许可证状态不是 ok（例如上游许可证待澄清）。
//
// 它是**策略拒绝**而不是参数错误或上游故障：安装流水线必须在写任何落点之前
// 检查它，HTTP 层映射为 422 并把 blocked_reason 原样带给用户 —— 否则用户只能
// 看到"安装失败"，不知道是包本身不允许装。
var ErrPluginBlocked = errors.New("plugin blocked")
