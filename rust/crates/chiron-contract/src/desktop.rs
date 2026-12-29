//! desktop IPC 频道索引：`contracts/desktop-ipc.json` 的结构化视图。
//!
//! 数据来源是 `frontend-vue/electron/preload.cjs` 的提取结果：每条记录有
//! `channel`（`desktop:*`）、`call`（`"invoke"` 或 `null`）与 `method`
//! （preload 里暴露给渲染进程的方法名，未映射时为 `null`）。

use crate::{ContractBundle, DesktopIpc};

impl ContractBundle {
    /// 全部 desktop IPC 频道，顺序与 `desktop-ipc.json` 一致（按 `channel` 排序）。
    pub fn desktop_channels(&self) -> &[DesktopIpc] {
        &self.desktop_ipc
    }

    /// 未映射到 preload 方法名的频道（`method` 为 `None`）。
    ///
    /// 这些频道在 preload 里只注册了 `ipcRenderer.on(...)` 监听或走的是统一通道，
    /// 没有独立的 exposeInMainWorld 方法名，因此前端只能通过通用桥接调用。
    pub fn unmapped_desktop_channels(&self) -> Vec<&DesktopIpc> {
        self.desktop_ipc
            .iter()
            .filter(|ipc| ipc.method.is_none())
            .collect()
    }

    /// 按频道名查找，例如 `desktop:project-roots`。
    pub fn find_desktop_channel(&self, channel: &str) -> Option<&DesktopIpc> {
        self.desktop_ipc.iter().find(|ipc| ipc.channel == channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EXPECTED_DESKTOP_CHANNEL_COUNT, EXPECTED_UNMAPPED_DESKTOP_CHANNEL_COUNT};

    #[test]
    fn desktop_channel_count_matches_contract_index() {
        let bundle = ContractBundle::load().expect("contracts parse");
        assert_eq!(
            bundle.desktop_channels().len(),
            EXPECTED_DESKTOP_CHANNEL_COUNT
        );
        assert_eq!(bundle.desktop_channels().len(), bundle.desktop_ipc.len());
        assert!(
            bundle
                .desktop_channels()
                .iter()
                .all(|ipc| ipc.channel.starts_with("desktop:"))
        );
    }

    #[test]
    fn unmapped_desktop_channels_match_known_count() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let unmapped = bundle.unmapped_desktop_channels();
        assert_eq!(unmapped.len(), EXPECTED_UNMAPPED_DESKTOP_CHANNEL_COUNT);
        assert!(unmapped.iter().all(|ipc| ipc.method.is_none()));
        let mapped = bundle.desktop_channels().len() - unmapped.len();
        assert_eq!(
            mapped,
            EXPECTED_DESKTOP_CHANNEL_COUNT - EXPECTED_UNMAPPED_DESKTOP_CHANNEL_COUNT
        );
        for channel in ["desktop:browser-view-attach", "desktop:wipe-local-data"] {
            assert!(
                unmapped.iter().any(|ipc| ipc.channel == channel),
                "expected {channel} to be unmapped"
            );
        }
    }

    #[test]
    fn find_desktop_channel_returns_preload_method() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let ipc = bundle
            .find_desktop_channel("desktop:project-roots")
            .expect("desktop:project-roots");
        assert_eq!(ipc.call.as_deref(), Some("invoke"));
        assert_eq!(ipc.method.as_deref(), Some("listProjectRoots"));
        assert!(bundle.find_desktop_channel("desktop:nope").is_none());
    }
}
