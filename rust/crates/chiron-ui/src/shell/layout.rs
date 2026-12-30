//! AppFrame 的纯布局逻辑：导航分组、侧栏宽度/断点与聊天内容列宽。
//!
//! 这里不依赖 GPUI 窗口，便于无窗口单测固定 DSH 的几何契约；渲染层只消费
//! 这些结果与 `dsh_tokens` 常量。

use crate::dsh_tokens::{
    DSH_COMPOSER_SIDE_CLEARANCE, DSH_COMPOSER_WIDTH_EXTRA, DSH_CONTENT_COLUMN_MAX_WIDTH,
    DSH_CONTENT_COLUMN_MIN_WIDTH, DSH_CONTENT_COLUMN_RATIO, DSH_SIDEBAR_AUTO_COLLAPSE,
    DSH_SIDEBAR_COLLAPSED_WIDTH, DSH_SIDEBAR_DEFAULT_WIDTH,
};
use crate::i18n::Msg;
use crate::icons::IconKind;

/// 侧栏中一个可折叠的导航分区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NavGroup {
    pub title: Msg,
    pub items: &'static [Msg],
}

/// 16 个导航页的分区信息架构。所有项仍只通过 `NAV_ITEMS` 暴露，分区不新增页面。
pub(crate) const NAV_GROUPS: &[NavGroup] = &[
    NavGroup {
        title: Msg::NavGroupWorkspace,
        items: &[
            Msg::NavHome,
            Msg::NavChat,
            Msg::NavWorkbench,
            Msg::NavKnowledge,
            Msg::NavMemory,
        ],
    },
    NavGroup {
        title: Msg::NavGroupCapabilities,
        items: &[
            Msg::NavSkills,
            Msg::NavAgents,
            Msg::NavPlugins,
            Msg::NavMarket,
            Msg::NavMedia,
            Msg::NavModels,
        ],
    },
    NavGroup {
        title: Msg::NavGroupAccount,
        items: &[
            Msg::NavNotifications,
            Msg::NavBilling,
            Msg::NavProfile,
            Msg::NavSettings,
            Msg::NavAdmin,
        ],
    },
];

/// 导航项的线性图标。图标仅作装饰，可访问名称来自页面标题。
pub(crate) const fn nav_icon(msg: Msg) -> IconKind {
    match msg {
        Msg::NavHome => IconKind::Sparkles,
        Msg::NavChat => IconKind::Send,
        Msg::NavWorkbench => IconKind::SquareTerminal,
        Msg::NavKnowledge => IconKind::BookOpen,
        Msg::NavMemory => IconKind::MemoryStick,
        Msg::NavSkills => IconKind::Wrench,
        Msg::NavAgents => IconKind::Bot,
        Msg::NavPlugins => IconKind::Zap,
        Msg::NavMarket => IconKind::Globe,
        Msg::NavMedia => IconKind::Image,
        Msg::NavNotifications => IconKind::Bell,
        Msg::NavBilling => IconKind::FileText,
        Msg::NavModels => IconKind::Cpu,
        Msg::NavProfile => IconKind::User,
        Msg::NavSettings => IconKind::Settings,
        Msg::NavAdmin => IconKind::Database,
        _ => IconKind::Info,
    }
}

/// `<1024` 自动折叠；显式覆盖值优先，允许用户在窄视口主动展开。
pub(crate) fn sidebar_collapsed_for_width(width: f32, explicit: Option<bool>) -> bool {
    explicit.unwrap_or(width < DSH_SIDEBAR_AUTO_COLLAPSE)
}

/// 侧栏宽度：默认 280，折叠 rail 56。
pub(crate) fn sidebar_width(collapsed: bool) -> f32 {
    if collapsed {
        DSH_SIDEBAR_COLLAPSED_WIDTH
    } else {
        DSH_SIDEBAR_DEFAULT_WIDTH
    }
}

/// 对话内容列宽：`clamp(680, 64%, 880)`，窄于 680 时退到可用宽度。
pub(crate) fn chat_column_width(available_width: f32) -> f32 {
    if available_width <= 0.0 {
        return 0.0;
    }
    (available_width * DSH_CONTENT_COLUMN_RATIO)
        .clamp(DSH_CONTENT_COLUMN_MIN_WIDTH, DSH_CONTENT_COLUMN_MAX_WIDTH)
        .min(available_width)
}

/// Composer 比内容列宽 32px，但为两侧各 16px 的间隙留出空间。
pub(crate) fn composer_column_width(available_width: f32) -> f32 {
    if available_width <= 0.0 {
        return 0.0;
    }
    let side_clearance = DSH_COMPOSER_SIDE_CLEARANCE * 2.0;
    (chat_column_width(available_width) + DSH_COMPOSER_WIDTH_EXTRA)
        .min((available_width - side_clearance).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::{
        NAV_GROUPS, chat_column_width, composer_column_width, nav_icon,
        sidebar_collapsed_for_width, sidebar_width,
    };
    use crate::dsh_tokens::{DSH_SIDEBAR_AUTO_COLLAPSE, DSH_SIDEBAR_COLLAPSED_WIDTH};
    use crate::i18n::Msg;
    use crate::shell::NAV_ITEMS;
    use std::collections::HashSet;

    #[test]
    fn nav_groups_cover_every_nav_item_once() {
        let grouped: Vec<Msg> = NAV_GROUPS
            .iter()
            .flat_map(|group| group.items.iter().copied())
            .collect();
        assert_eq!(grouped.len(), NAV_ITEMS.len());
        let unique: HashSet<Msg> = grouped.iter().copied().collect();
        assert_eq!(unique.len(), grouped.len());
        for item in NAV_ITEMS {
            assert!(grouped.contains(item), "导航项 {item:?} 未出现在任何分区");
        }
        assert_eq!(NAV_GROUPS.len(), 3);
    }

    #[test]
    fn every_nav_item_has_a_linear_icon() {
        for item in NAV_ITEMS {
            assert_ne!(nav_icon(*item), crate::icons::IconKind::Info);
        }
        assert_eq!(nav_icon(Msg::NavChat), crate::icons::IconKind::Send);
        assert_eq!(nav_icon(Msg::NavSettings), crate::icons::IconKind::Settings);
    }

    #[test]
    fn sidebar_is_280_expanded_and_56_in_rail() {
        assert_eq!(sidebar_width(false), 280.0);
        assert_eq!(sidebar_width(true), DSH_SIDEBAR_COLLAPSED_WIDTH);
        assert_eq!(sidebar_width(true), 56.0);
    }

    #[test]
    fn sidebar_auto_collapses_below_1024_but_explicit_choice_wins() {
        assert_eq!(DSH_SIDEBAR_AUTO_COLLAPSE, 1024.0);
        assert!(!sidebar_collapsed_for_width(1024.0, None));
        assert!(sidebar_collapsed_for_width(1023.9, None));
        assert!(!sidebar_collapsed_for_width(800.0, Some(false)));
        assert!(sidebar_collapsed_for_width(1440.0, Some(true)));
    }

    #[test]
    fn chat_column_uses_clamp_680_64_percent_880() {
        assert_eq!(chat_column_width(0.0), 0.0);
        assert_eq!(chat_column_width(500.0), 500.0);
        assert_eq!(chat_column_width(1000.0), 680.0);
        assert!((chat_column_width(1160.0) - 742.4).abs() < 0.001);
        assert_eq!(chat_column_width(1400.0), 880.0);
    }

    #[test]
    fn composer_is_32px_wider_than_column_with_side_clearance() {
        assert!((composer_column_width(1160.0) - 774.4).abs() < 0.001);
        assert_eq!(composer_column_width(1400.0), 912.0);
        assert_eq!(composer_column_width(500.0), 468.0);
    }
}
