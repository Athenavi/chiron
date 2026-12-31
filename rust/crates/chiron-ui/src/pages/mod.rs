//! DSH 页面并行开发槽位：每个页面一个独立模块/文件。
//!
//! 页面 agent 只修改自己的 `pages/<name>.rs`，不要改 `shell.rs` / `shell/**` / `i18n.rs`
//! 或其他页面；页面应使用真实 `ChironClient` 数据与动作（禁止假数据/假成功），并暴露
//! 可供 Shell owner 接入的独立页面实体或渲染函数。最终由 Shell owner/root 把页面接入
//! `AppShell` 导航与主题/语言切换；未接入前不得在文档中宣称页面已完成。

pub mod admin;
pub mod agents;
pub mod billing;
pub mod home;
pub mod knowledge;
pub mod login;
pub mod market;
pub mod media;
pub mod memory;
pub mod models;
pub mod not_found;
pub mod notifications;
pub mod plugins;
pub mod profile;
pub mod schema_mismatch;
pub mod settings;
pub mod skills;
pub mod startup_center;
pub mod welcome;
pub mod workbench;
