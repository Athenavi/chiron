//! 设备桥 / CUA 运行状态的桌面宿主适配（P0-3）。
//!
//! 把真实的 [`DeviceBridgeHandle`] 状态（watch 通道当前值）与 [`CuaExecutor`] 可用性
//! 转成 Settings 页所需的 [`DeviceBridgeSnapshot`]。约束：
//! - 只读当前内存状态，`snapshot()` 立即返回：不发网络请求、不启动设备桥、不阻塞 UI；
//! - 不把 `key_id`、本地工作区路径或任何 token/票据/私钥写入快照；
//! - local 模式如实返回“不启用”；remote 未 opt-in 返回“未启用”；启动失败记录稳定原因码。

use std::sync::Mutex;

use chiron_ui::pages::settings::{
    DeviceBridgeMode, DeviceBridgePhase, DeviceBridgeSnapshot, DeviceBridgeStatusSource,
};
use tokio::sync::watch;

use crate::device::{
    BridgePhase, BridgeStatus, CuaExecutor, DeviceBridgeHandle, cua_opt_in, device_fs_opt_in,
};

/// 设备桥后台线程启动失败时记录的稳定原因码（详见 Settings 的原因码三语映射）。
pub(crate) const BRIDGE_SPAWN_FAILED: &str = "device_bridge_spawn_failed";
/// 远程模式缺少 `connection.api_url`、无法构造桥配置时记录的稳定原因码。
pub(crate) const BRIDGE_NOT_CONFIGURED: &str = "device_bridge_not_configured";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CuaState {
    available: bool,
    reason: &'static str,
}

enum BridgeSlot {
    /// 没有启动桥（local，或 remote 未 opt-in）。
    NotStarted,
    /// 尝试启动但失败；只保存稳定原因码。
    Failed(&'static str),
    /// 已启动：持有桥状态 watch 通道的接收端，实时读取最新发布值。
    Running(Mutex<watch::Receiver<BridgeStatus>>),
}

/// 桌面端真实状态源，安装在 Settings 的进程级状态槽里。
///
/// `snapshot()` 只读内存状态（watch 当前值），UI 调用不会阻塞。桥句柄本身仍由 `main`
/// 持有并负责退出时 `shutdown`；这里只克隆一个状态接收端。
pub(crate) struct DesktopDeviceStatusSource {
    mode: DeviceBridgeMode,
    fs_opt_in: bool,
    cua_opt_in: bool,
    cua: CuaState,
    bridge: BridgeSlot,
}

impl DesktopDeviceStatusSource {
    /// local 模式：真实结果是“本地模式不启用设备桥”。
    pub(crate) fn local() -> Self {
        Self {
            mode: DeviceBridgeMode::Local,
            fs_opt_in: false,
            cua_opt_in: false,
            cua: CuaState {
                available: false,
                reason: "",
            },
            bridge: BridgeSlot::NotStarted,
        }
    }

    /// remote 模式、尚未决定是否启动桥：读取真实的进程 opt-in 环境与 CUA 可用性。
    pub(crate) fn remote(cua: &dyn CuaExecutor) -> Self {
        Self::remote_with(cua, device_fs_opt_in(), cua_opt_in())
    }

    /// 显式传入 opt-in 值的 remote 构造（测试用；生产走 [`Self::remote`]）。
    pub(crate) fn remote_with(cua: &dyn CuaExecutor, fs_opt_in: bool, cua_opt_in: bool) -> Self {
        Self::with_cua_state(
            cua.available(),
            cua.unavailable_reason(),
            fs_opt_in,
            cua_opt_in,
        )
    }

    fn with_cua_state(
        cua_available: bool,
        cua_reason: &'static str,
        fs_opt_in: bool,
        cua_opt_in: bool,
    ) -> Self {
        Self {
            mode: DeviceBridgeMode::Remote,
            fs_opt_in,
            cua_opt_in,
            cua: CuaState {
                available: cua_available,
                reason: cua_reason,
            },
            bridge: BridgeSlot::NotStarted,
        }
    }

    /// 记住已启动的桥：克隆其状态 watch 接收端，之后每次 `snapshot()` 都读取最新发布值。
    pub(crate) fn attach_bridge(&mut self, handle: &DeviceBridgeHandle) {
        self.bridge = BridgeSlot::Running(Mutex::new(handle.subscribe()));
    }

    /// 记录“桥未能启动”的真实原因；只影响 remote 模式。
    pub(crate) fn record_start_failure(&mut self, reason: &'static str) {
        if self.mode == DeviceBridgeMode::Remote {
            self.bridge = BridgeSlot::Failed(reason);
        }
    }
}

impl DeviceBridgeStatusSource for DesktopDeviceStatusSource {
    fn snapshot(&self) -> Result<DeviceBridgeSnapshot, String> {
        let cua_reason = (!self.cua.reason.trim().is_empty()).then_some(self.cua.reason);
        match &self.bridge {
            BridgeSlot::Running(receiver) => {
                let status: BridgeStatus = {
                    let receiver = receiver
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let current = receiver.borrow();
                    BridgeStatus::clone(&current)
                };
                Ok(snapshot_from_bridge(
                    self.fs_opt_in,
                    self.cua_opt_in,
                    self.cua.available,
                    cua_reason,
                    &status,
                ))
            }
            BridgeSlot::Failed(reason) => Ok(snapshot_not_started(
                self.mode,
                self.fs_opt_in,
                self.cua_opt_in,
                self.cua.available,
                cua_reason,
                Some(*reason),
            )),
            BridgeSlot::NotStarted => Ok(snapshot_not_started(
                self.mode,
                self.fs_opt_in,
                self.cua_opt_in,
                self.cua.available,
                cua_reason,
                None,
            )),
        }
    }
}

/// 把桌面 `BridgePhase` 映射为 UI DTO 阶段。`Online` 的能力列表单独从
/// `BridgeStatus::capabilities` 复制，不在阶段里重复保存。
fn map_phase(phase: &BridgePhase) -> DeviceBridgePhase {
    match phase {
        BridgePhase::Starting => DeviceBridgePhase::Starting,
        BridgePhase::NotSignedIn => DeviceBridgePhase::NotSignedIn,
        BridgePhase::Connecting => DeviceBridgePhase::Connecting,
        BridgePhase::Online { .. } => DeviceBridgePhase::Online,
        BridgePhase::Retrying { attempt, delay_ms } => DeviceBridgePhase::Retrying {
            attempt: *attempt,
            delay_ms: *delay_ms,
        },
        BridgePhase::Revoked => DeviceBridgePhase::Revoked,
        BridgePhase::Unauthorized => DeviceBridgePhase::Unauthorized,
        BridgePhase::Incompatible => DeviceBridgePhase::Incompatible,
        BridgePhase::Replaced => DeviceBridgePhase::Replaced,
        BridgePhase::ConfigChanged => DeviceBridgePhase::ConfigChanged,
        BridgePhase::Failed { reason } => DeviceBridgePhase::Failed {
            reason: (*reason).to_owned(),
        },
        BridgePhase::Stopped => DeviceBridgePhase::Stopped,
    }
}

/// 已启动桥的快照：只复制 UI 需要的字段。`key_id`、本地 `root` 路径与任何秘密都不进入
/// 快照（`DeviceBridgeSnapshot` 本身也没有对应字段）。
fn snapshot_from_bridge(
    fs_opt_in: bool,
    cua_opt_in: bool,
    cua_available: bool,
    cua_reason: Option<&str>,
    status: &BridgeStatus,
) -> DeviceBridgeSnapshot {
    let root_id = status.root_id.map(str::to_owned);
    let workspace_open = root_id.is_some();
    DeviceBridgeSnapshot {
        mode: DeviceBridgeMode::Remote,
        fs_opt_in,
        cua_opt_in,
        bridge_started: true,
        phase: map_phase(&status.phase),
        audience: status.audience.clone(),
        device_id: status.device_id.clone(),
        capabilities: status.capabilities.clone(),
        cua_available,
        cua_reason: cua_reason.map(str::to_owned),
        workspace_open,
        root_id,
        last_error: status.last_error.map(str::to_owned),
    }
}

/// 未启动/启动失败时的快照：如实标注未启动与（可选）失败原因，不虚构身份或能力。
fn snapshot_not_started(
    mode: DeviceBridgeMode,
    fs_opt_in: bool,
    cua_opt_in: bool,
    cua_available: bool,
    cua_reason: Option<&str>,
    start_failure: Option<&str>,
) -> DeviceBridgeSnapshot {
    let failed = start_failure.filter(|_| mode == DeviceBridgeMode::Remote);
    let phase = match failed {
        Some(reason) => DeviceBridgePhase::Failed {
            reason: reason.to_owned(),
        },
        None => DeviceBridgePhase::NotStarted,
    };
    DeviceBridgeSnapshot {
        mode,
        fs_opt_in,
        cua_opt_in,
        bridge_started: false,
        phase,
        audience: None,
        device_id: None,
        capabilities: Vec::new(),
        cua_available,
        cua_reason: cua_reason.map(str::to_owned),
        workspace_open: false,
        root_id: None,
        last_error: failed.map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BRIDGE_SPAWN_FAILED, BridgeSlot, DesktopDeviceStatusSource, map_phase,
        snapshot_from_bridge, snapshot_not_started,
    };
    use crate::device::{BridgePhase, BridgeStatus, CuaExecutor, RealCuaExecutor, RealCuaOptions};
    use chiron_ui::pages::settings::{
        DeviceBridgeMode, DeviceBridgePhase, DeviceBridgeSnapshot, DeviceBridgeStatusSource,
        DeviceBridgeSummary,
    };
    use std::path::PathBuf;
    use tokio::sync::watch;

    /// 关闭 opt-in 的真实执行器：不读环境、不碰驱动/网络，只验证真实原因码被带入快照。
    fn cua_without_opt_in() -> RealCuaExecutor {
        let options = RealCuaOptions {
            opt_in: Some(false),
            ..RealCuaOptions::default()
        };
        assert!(!options.opt_in.unwrap_or(true));
        RealCuaExecutor::with_options(PathBuf::from("unused-install-root"), options)
    }

    fn status(phase: BridgePhase) -> BridgeStatus {
        BridgeStatus {
            phase,
            ..BridgeStatus::default()
        }
    }

    #[test]
    fn local_source_reports_local_mode_without_any_bridge_or_capability() {
        let source = DesktopDeviceStatusSource::local();
        let snapshot = source.snapshot().expect("local snapshot never fails");
        assert_eq!(snapshot.mode, DeviceBridgeMode::Local);
        assert_eq!(snapshot.phase, DeviceBridgePhase::NotStarted);
        assert!(!snapshot.bridge_started);
        assert!(!snapshot.fs_opt_in && !snapshot.cua_opt_in && !snapshot.cua_available);
        assert!(snapshot.cua_reason.is_none());
        assert!(!snapshot.workspace_open && snapshot.root_id.is_none());
        assert!(snapshot.capabilities.is_empty());
        assert!(snapshot.audience.is_none() && snapshot.device_id.is_none());
        assert!(snapshot.last_error.is_none());
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::LocalMode);

        // local 模式即使被误要求记录启动失败，也仍然只是“本地模式不启用”。
        let mut source = DesktopDeviceStatusSource::local();
        source.record_start_failure(BRIDGE_SPAWN_FAILED);
        let snapshot = source.snapshot().expect("local snapshot");
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::LocalMode);
        assert!(snapshot.last_error.is_none());
    }

    #[test]
    fn remote_without_opt_in_reports_not_enabled_and_the_real_cua_reason() {
        let cua = cua_without_opt_in();
        assert!(!cua.available());
        let source = DesktopDeviceStatusSource::remote_with(&cua, false, false);
        let snapshot = source.snapshot().expect("snapshot");
        assert_eq!(snapshot.mode, DeviceBridgeMode::Remote);
        assert!(!snapshot.bridge_started);
        assert_eq!(snapshot.phase, DeviceBridgePhase::NotStarted);
        assert!(!snapshot.fs_opt_in && !snapshot.cua_opt_in);
        assert!(!snapshot.cua_available);
        assert_eq!(
            snapshot.cua_reason.as_deref(),
            Some("cua_disabled_set_CHIRON_CUA_1_to_opt_in")
        );
        assert!(snapshot.capabilities.is_empty());
        assert!(!snapshot.workspace_open);
        assert!(snapshot.root_id.is_none());
        assert!(snapshot.last_error.is_none());
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Disabled);
    }

    #[test]
    fn cua_opt_in_with_unavailable_host_is_still_not_enabled() {
        let cua = cua_without_opt_in();
        let source = DesktopDeviceStatusSource::remote_with(&cua, false, true);
        let snapshot = source.snapshot().expect("snapshot");
        assert!(snapshot.cua_opt_in);
        assert!(!snapshot.cua_available);
        assert!(!snapshot.bridge_started);
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Disabled);
    }

    #[test]
    fn opted_in_remote_is_not_connected_until_a_started_bridge_publishes_online() {
        let source = DesktopDeviceStatusSource::with_cua_state(
            true,
            "cua_standard_unisolated_requires_local_once_consent",
            false,
            true,
        );
        let snapshot = source.snapshot().expect("snapshot");
        assert!(!snapshot.bridge_started);
        assert_eq!(snapshot.phase, DeviceBridgePhase::NotStarted);
        assert_eq!(
            snapshot.summary(),
            DeviceBridgeSummary::NotStarted,
            "opted-in but not started must not be shown as enabled/online"
        );
        assert!(snapshot.cua_available);
        assert_eq!(
            snapshot.cua_reason.as_deref(),
            Some("cua_standard_unisolated_requires_local_once_consent")
        );

        let fs_only = DesktopDeviceStatusSource::with_cua_state(false, "", true, false);
        let snapshot = fs_only.snapshot().expect("snapshot");
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::NotStarted);
        assert!(
            snapshot.cua_reason.is_none(),
            "an empty reason must not be surfaced"
        );
    }

    #[test]
    fn start_failures_are_reported_as_errors_with_a_stable_reason() {
        let cua = cua_without_opt_in();
        let mut source = DesktopDeviceStatusSource::remote_with(&cua, true, false);
        source.record_start_failure(BRIDGE_SPAWN_FAILED);
        let snapshot = source.snapshot().expect("snapshot");
        assert!(!snapshot.bridge_started);
        assert_eq!(
            snapshot.phase,
            DeviceBridgePhase::Failed {
                reason: BRIDGE_SPAWN_FAILED.to_owned()
            }
        );
        assert_eq!(snapshot.last_error.as_deref(), Some(BRIDGE_SPAWN_FAILED));
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Failed);
        assert!(snapshot.audience.is_none() && snapshot.device_id.is_none());
    }

    #[test]
    fn every_bridge_phase_maps_one_to_one_without_upgrading_to_online() {
        let cases = [
            (BridgePhase::Starting, DeviceBridgePhase::Starting),
            (BridgePhase::NotSignedIn, DeviceBridgePhase::NotSignedIn),
            (BridgePhase::Connecting, DeviceBridgePhase::Connecting),
            (
                BridgePhase::Online {
                    capabilities: vec!["fs.read".to_owned()],
                },
                DeviceBridgePhase::Online,
            ),
            (
                BridgePhase::Retrying {
                    attempt: 4,
                    delay_ms: 12000,
                },
                DeviceBridgePhase::Retrying {
                    attempt: 4,
                    delay_ms: 12000,
                },
            ),
            (BridgePhase::Revoked, DeviceBridgePhase::Revoked),
            (BridgePhase::Unauthorized, DeviceBridgePhase::Unauthorized),
            (BridgePhase::Incompatible, DeviceBridgePhase::Incompatible),
            (BridgePhase::Replaced, DeviceBridgePhase::Replaced),
            (BridgePhase::ConfigChanged, DeviceBridgePhase::ConfigChanged),
            (
                BridgePhase::Failed {
                    reason: "device_http_client_unavailable",
                },
                DeviceBridgePhase::Failed {
                    reason: "device_http_client_unavailable".to_owned(),
                },
            ),
            (BridgePhase::Stopped, DeviceBridgePhase::Stopped),
        ];
        for (host, expected) in cases {
            let snapshot = snapshot_from_bridge(true, false, false, None, &status(host.clone()));
            assert_eq!(snapshot.phase, expected, "{host:?}");
            assert!(snapshot.bridge_started);
            assert_eq!(snapshot.mode, DeviceBridgeMode::Remote);
            if !matches!(host, BridgePhase::Online { .. }) {
                assert_ne!(
                    snapshot.summary(),
                    DeviceBridgeSummary::Connected,
                    "{host:?} must not be presented as connected"
                );
            }
        }
        assert_eq!(
            snapshot_from_bridge(
                true,
                false,
                false,
                None,
                &status(BridgePhase::Online {
                    capabilities: Vec::new()
                })
            )
            .summary(),
            DeviceBridgeSummary::Connected
        );
        assert_eq!(map_phase(&BridgePhase::Stopped), DeviceBridgePhase::Stopped);
    }

    #[test]
    fn snapshot_copies_safe_fields_and_never_leaks_key_id_or_local_paths() {
        let host = BridgeStatus {
            phase: BridgePhase::Online {
                capabilities: vec!["fs.list".to_owned(), "fs.read".to_owned()],
            },
            audience: Some("https://chat.example.test".to_owned()),
            device_id: Some("device-7f3a".to_owned()),
            key_id: Some("key-secret-identifier".to_owned()),
            root_id: Some("workspace"),
            root: Some(PathBuf::from(r"C:\Users\private-person\Chiron\workspace")),
            capabilities: vec!["fs.list".to_owned(), "fs.read".to_owned()],
            last_error: None,
        };
        let snapshot = snapshot_from_bridge(true, false, false, None, &host);
        assert_eq!(
            snapshot.audience.as_deref(),
            Some("https://chat.example.test")
        );
        assert_eq!(snapshot.device_id.as_deref(), Some("device-7f3a"));
        assert_eq!(snapshot.capabilities, ["fs.list", "fs.read"]);
        assert!(snapshot.fs_opt_in);
        assert!(!snapshot.cua_opt_in);
        assert!(snapshot.workspace_open);
        assert_eq!(snapshot.root_id.as_deref(), Some("workspace"));
        assert!(snapshot.last_error.is_none());
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Connected);

        let rendered = format!("{snapshot:?}");
        assert!(
            !rendered.contains("key-secret-identifier"),
            "key ids must not enter the Settings snapshot"
        );
        assert!(
            !rendered.contains("private-person") && !rendered.contains(r"C:\Users"),
            "local workspace paths must not enter the Settings snapshot"
        );
        for forbidden in ["token", "ticket", "private_key", "bearer"] {
            assert!(
                !rendered.to_lowercase().contains(forbidden),
                "snapshot must not contain secret-like field {forbidden}"
            );
        }
    }

    #[test]
    fn workspace_is_open_only_when_the_bridge_published_a_root_id() {
        let with_root = BridgeStatus {
            root_id: Some("workspace"),
            ..status(BridgePhase::Online {
                capabilities: Vec::new(),
            })
        };
        let snapshot = snapshot_from_bridge(true, false, false, None, &with_root);
        assert!(snapshot.workspace_open);
        assert_eq!(snapshot.root_id.as_deref(), Some("workspace"));

        // 仅有一个未映射的本地路径、没有 root_id：对服务器并未开放，不能显示为开放。
        let path_only = BridgeStatus {
            root: Some(PathBuf::from(r"C:\Users\private-person\Chiron\workspace")),
            ..status(BridgePhase::Connecting)
        };
        let snapshot = snapshot_from_bridge(true, false, false, None, &path_only);
        assert!(!snapshot.workspace_open);
        assert!(snapshot.root_id.is_none());
        assert!(!format!("{snapshot:?}").contains("private-person"));
    }

    #[test]
    fn last_error_and_retry_details_are_passed_through_for_localized_display() {
        let host = BridgeStatus {
            phase: BridgePhase::Retrying {
                attempt: 2,
                delay_ms: 5000,
            },
            last_error: Some("device_ticket_timeout"),
            capabilities: vec!["fs.read".to_owned()],
            ..BridgeStatus::default()
        };
        let snapshot = snapshot_from_bridge(true, false, false, None, &host);
        assert_eq!(
            snapshot.last_error.as_deref(),
            Some("device_ticket_timeout")
        );
        assert_eq!(
            snapshot.phase,
            DeviceBridgePhase::Retrying {
                attempt: 2,
                delay_ms: 5000
            }
        );
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Retrying);
        assert_eq!(snapshot.capabilities, ["fs.read"]);
    }

    #[test]
    fn every_snapshot_reads_the_latest_bridge_status_without_blocking() {
        let (tx, rx) = watch::channel(status(BridgePhase::Starting));
        let mut source = DesktopDeviceStatusSource::with_cua_state(false, "", true, false);
        source.bridge = BridgeSlot::Running(std::sync::Mutex::new(rx));

        let first = source.snapshot().expect("snapshot");
        assert!(first.bridge_started);
        assert_eq!(first.phase, DeviceBridgePhase::Starting);
        assert_eq!(first.summary(), DeviceBridgeSummary::Starting);

        let _ = tx.send_replace(BridgeStatus {
            phase: BridgePhase::NotSignedIn,
            audience: Some("https://chat.example.test".to_owned()),
            device_id: Some("device-7f3a".to_owned()),
            last_error: Some("session_token_unreadable"),
            ..BridgeStatus::default()
        });
        let second = source.snapshot().expect("snapshot");
        assert_eq!(second.phase, DeviceBridgePhase::NotSignedIn);
        assert_eq!(second.summary(), DeviceBridgeSummary::WaitingForSignIn);
        assert_eq!(
            second.audience.as_deref(),
            Some("https://chat.example.test")
        );
        assert_eq!(second.device_id.as_deref(), Some("device-7f3a"));
        assert_eq!(
            second.last_error.as_deref(),
            Some("session_token_unreadable")
        );

        let _ = tx.send_replace(BridgeStatus {
            phase: BridgePhase::Online {
                capabilities: vec!["fs.list".to_owned(), "fs.read".to_owned()],
            },
            audience: Some("https://chat.example.test".to_owned()),
            device_id: Some("device-7f3a".to_owned()),
            root_id: Some("workspace"),
            root: Some(PathBuf::from(r"C:\Users\private-person\Chiron\workspace")),
            capabilities: vec!["fs.list".to_owned(), "fs.read".to_owned()],
            last_error: None,
            ..BridgeStatus::default()
        });
        let third = source.snapshot().expect("snapshot");
        assert_eq!(third.summary(), DeviceBridgeSummary::Connected);
        assert!(third.workspace_open);
        assert_eq!(third.root_id.as_deref(), Some("workspace"));
        assert_eq!(third.capabilities, ["fs.list", "fs.read"]);
        assert!(third.last_error.is_none());
        assert!(!format!("{third:?}").contains("private-person"));
    }

    #[test]
    fn snapshot_not_started_never_invents_identity_or_workspace() {
        let snapshot = snapshot_not_started(
            DeviceBridgeMode::Remote,
            true,
            false,
            false,
            Some("cua_disabled_set_CHIRON_CUA_1_to_opt_in"),
            None,
        );
        assert_eq!(
            snapshot,
            DeviceBridgeSnapshot {
                mode: DeviceBridgeMode::Remote,
                fs_opt_in: true,
                cua_opt_in: false,
                bridge_started: false,
                phase: DeviceBridgePhase::NotStarted,
                audience: None,
                device_id: None,
                capabilities: Vec::new(),
                cua_available: false,
                cua_reason: Some("cua_disabled_set_CHIRON_CUA_1_to_opt_in".to_owned()),
                workspace_open: false,
                root_id: None,
                last_error: None,
            }
        );

        // local 模式不携带任何 remote 失败原因。
        let local = snapshot_not_started(
            DeviceBridgeMode::Local,
            false,
            false,
            false,
            None,
            Some(BRIDGE_SPAWN_FAILED),
        );
        assert_eq!(local.summary(), DeviceBridgeSummary::LocalMode);
        assert!(local.last_error.is_none());
    }
}
