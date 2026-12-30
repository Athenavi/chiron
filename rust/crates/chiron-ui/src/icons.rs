//! DSH 线性图标层（Chiron 自有语义映射，不引入 DSH 品牌资产）。
//!
//! 图标使用 Lucide 的线性 SVG（24×24 viewBox、`stroke="currentColor"`），
//! 通过 `gpui_kit::component::Icon::data` 直接内嵌渲染：**不依赖应用注册的资产源**，
//! native 与 wasm 使用同一份字节，也不会在 wasm 端发起 CDN 请求。
//! [`IconKind`] 是 Chiron 的语义名字（例如 `Send`、`Stop`、`Database`），
//! 到 Lucide 文件的映射集中在 [`IconKind::path`] / [`IconKind::svg`]，页面不应
//! 直接出现字符箭头（`▾`、`▸`）或硬编码图标路径。
//!
//! # 复用与自建
//!
//! - SVG 源：取自 `gpui-kit-assets 1.2.0` 的 Lucide 集合（未使用 DSH 的鲸鱼/字标）。
//! - 绘制：复用 `gpui_kit::component::Icon`（`Icon::data`、尺寸与颜色）。
//! - 本模块自建：语义枚举、必要的图标集合、映射与纯函数测试。
//!
//! # 许可
//!
//! Lucide 以 ISC License 发布（Feather 部分为 MIT），版权与许可全文：
//!
//! ```text
//! ISC License
//!
//! Copyright (c) for portions of Lucide are held by Cole Bemis 2013-2022 as part of
//! Feather (MIT). All other copyright (c) for Lucide are held by Lucide Contributors 2022.
//!
//! Permission to use, copy, modify, and/or distribute this software for any purpose
//! with or without fee is hereby granted, provided that the above copyright notice
//! and this permission notice appear in all copies.
//!
//! THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH
//! REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND
//! FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
//! INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS
//! OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
//! TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF
//! THIS SOFTWARE.
//! ```

#[path = "dsh_icon_data.rs"]
pub(crate) mod data;

use gpui_kit::component::{Icon as GpuiIcon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{App, Hsla, IntoElement, RenderOnce, Styled as _, Window, px};

/// Chiron 线性图标的语义名字。
///
/// 变体按用途命名而不是按文件命名，后续换图标集时页面无需改动；当前映射到
/// Lucide 文件，见 [`IconKind::path`]。`Close` 使用 Lucide 的 `x`，`Stop`
/// 使用 `circle-stop`，`Send` 使用 `send`，`Refresh` 使用 `refresh-cw`。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IconKind {
    ChevronDown,
    ChevronUp,
    ChevronLeft,
    ChevronRight,
    ChevronsUpDown,
    Send,
    Stop,
    Copy,
    Settings,
    Search,
    Plus,
    Close,
    Folder,
    FolderOpen,
    File,
    FileText,
    Database,
    Terminal,
    SquareTerminal,
    Check,
    CheckCheck,
    CircleAlert,
    CircleCheck,
    CircleX,
    CircleHelp,
    Info,
    TriangleAlert,
    Ellipsis,
    EllipsisVertical,
    Pen,
    Trash,
    Download,
    Upload,
    Refresh,
    Play,
    Pause,
    Spinner,
    Bot,
    User,
    Menu,
    PanelLeft,
    PanelLeftClose,
    PanelRight,
    Globe,
    Sun,
    Moon,
    ExternalLink,
    Eye,
    EyeOff,
    Clock,
    Paperclip,
    Image,
    Maximize,
    Minimize,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUpRight,
    Link,
    Bell,
    BookOpen,
    Cpu,
    HardDrive,
    MemoryStick,
    Wrench,
    Zap,
    Sparkles,
    Filter,
}

impl IconKind {
    /// 全部可用语义图标，供图标选择器/测试遍历。顺序与枚举声明一致。
    pub const ALL: &'static [IconKind] = &[
        IconKind::ChevronDown,
        IconKind::ChevronUp,
        IconKind::ChevronLeft,
        IconKind::ChevronRight,
        IconKind::ChevronsUpDown,
        IconKind::Send,
        IconKind::Stop,
        IconKind::Copy,
        IconKind::Settings,
        IconKind::Search,
        IconKind::Plus,
        IconKind::Close,
        IconKind::Folder,
        IconKind::FolderOpen,
        IconKind::File,
        IconKind::FileText,
        IconKind::Database,
        IconKind::Terminal,
        IconKind::SquareTerminal,
        IconKind::Check,
        IconKind::CheckCheck,
        IconKind::CircleAlert,
        IconKind::CircleCheck,
        IconKind::CircleX,
        IconKind::CircleHelp,
        IconKind::Info,
        IconKind::TriangleAlert,
        IconKind::Ellipsis,
        IconKind::EllipsisVertical,
        IconKind::Pen,
        IconKind::Trash,
        IconKind::Download,
        IconKind::Upload,
        IconKind::Refresh,
        IconKind::Play,
        IconKind::Pause,
        IconKind::Spinner,
        IconKind::Bot,
        IconKind::User,
        IconKind::Menu,
        IconKind::PanelLeft,
        IconKind::PanelLeftClose,
        IconKind::PanelRight,
        IconKind::Globe,
        IconKind::Sun,
        IconKind::Moon,
        IconKind::ExternalLink,
        IconKind::Eye,
        IconKind::EyeOff,
        IconKind::Clock,
        IconKind::Paperclip,
        IconKind::Image,
        IconKind::Maximize,
        IconKind::Minimize,
        IconKind::ArrowUp,
        IconKind::ArrowDown,
        IconKind::ArrowLeft,
        IconKind::ArrowRight,
        IconKind::ArrowUpRight,
        IconKind::Link,
        IconKind::Bell,
        IconKind::BookOpen,
        IconKind::Cpu,
        IconKind::HardDrive,
        IconKind::MemoryStick,
        IconKind::Wrench,
        IconKind::Zap,
        IconKind::Sparkles,
        IconKind::Filter,
    ];

    /// 对应的 Lucide 资产路径（仅用于诊断与测试；渲染不读取资产源）。
    pub const fn path(self) -> &'static str {
        match self {
            IconKind::ChevronDown => "icons/chevron-down.svg",
            IconKind::ChevronUp => "icons/chevron-up.svg",
            IconKind::ChevronLeft => "icons/chevron-left.svg",
            IconKind::ChevronRight => "icons/chevron-right.svg",
            IconKind::ChevronsUpDown => "icons/chevrons-up-down.svg",
            IconKind::Send => "icons/send.svg",
            IconKind::Stop => "icons/circle-stop.svg",
            IconKind::Copy => "icons/copy.svg",
            IconKind::Settings => "icons/settings.svg",
            IconKind::Search => "icons/search.svg",
            IconKind::Plus => "icons/plus.svg",
            IconKind::Close => "icons/x.svg",
            IconKind::Folder => "icons/folder.svg",
            IconKind::FolderOpen => "icons/folder-open.svg",
            IconKind::File => "icons/file.svg",
            IconKind::FileText => "icons/file-text.svg",
            IconKind::Database => "icons/database.svg",
            IconKind::Terminal => "icons/terminal.svg",
            IconKind::SquareTerminal => "icons/square-terminal.svg",
            IconKind::Check => "icons/check.svg",
            IconKind::CheckCheck => "icons/check-check.svg",
            IconKind::CircleAlert => "icons/circle-alert.svg",
            IconKind::CircleCheck => "icons/circle-check.svg",
            IconKind::CircleX => "icons/circle-x.svg",
            IconKind::CircleHelp => "icons/circle-question-mark.svg",
            IconKind::Info => "icons/info.svg",
            IconKind::TriangleAlert => "icons/triangle-alert.svg",
            IconKind::Ellipsis => "icons/ellipsis.svg",
            IconKind::EllipsisVertical => "icons/ellipsis-vertical.svg",
            IconKind::Pen => "icons/pen.svg",
            IconKind::Trash => "icons/trash.svg",
            IconKind::Download => "icons/download.svg",
            IconKind::Upload => "icons/upload.svg",
            IconKind::Refresh => "icons/refresh-cw.svg",
            IconKind::Play => "icons/play.svg",
            IconKind::Pause => "icons/pause.svg",
            IconKind::Spinner => "icons/loader-circle.svg",
            IconKind::Bot => "icons/bot.svg",
            IconKind::User => "icons/user.svg",
            IconKind::Menu => "icons/menu.svg",
            IconKind::PanelLeft => "icons/panel-left.svg",
            IconKind::PanelLeftClose => "icons/panel-left-close.svg",
            IconKind::PanelRight => "icons/panel-right.svg",
            IconKind::Globe => "icons/globe.svg",
            IconKind::Sun => "icons/sun.svg",
            IconKind::Moon => "icons/moon.svg",
            IconKind::ExternalLink => "icons/external-link.svg",
            IconKind::Eye => "icons/eye.svg",
            IconKind::EyeOff => "icons/eye-off.svg",
            IconKind::Clock => "icons/clock.svg",
            IconKind::Paperclip => "icons/paperclip.svg",
            IconKind::Image => "icons/image.svg",
            IconKind::Maximize => "icons/maximize.svg",
            IconKind::Minimize => "icons/minimize.svg",
            IconKind::ArrowUp => "icons/arrow-up.svg",
            IconKind::ArrowDown => "icons/arrow-down.svg",
            IconKind::ArrowLeft => "icons/arrow-left.svg",
            IconKind::ArrowRight => "icons/arrow-right.svg",
            IconKind::ArrowUpRight => "icons/arrow-up-right.svg",
            IconKind::Link => "icons/link.svg",
            IconKind::Bell => "icons/bell.svg",
            IconKind::BookOpen => "icons/book-open.svg",
            IconKind::Cpu => "icons/cpu.svg",
            IconKind::HardDrive => "icons/hard-drive.svg",
            IconKind::MemoryStick => "icons/memory-stick.svg",
            IconKind::Wrench => "icons/wrench.svg",
            IconKind::Zap => "icons/zap.svg",
            IconKind::Sparkles => "icons/sparkles.svg",
            IconKind::Filter => "icons/funnel.svg",
        }
    }

    /// 内嵌 SVG 源。始终以 `<svg` 开头，`stroke="currentColor"` 由 GPUI 着色。
    pub fn svg(self) -> &'static str {
        match self {
            IconKind::ChevronDown => data::CHEVRONDOWN,
            IconKind::ChevronUp => data::CHEVRONUP,
            IconKind::ChevronLeft => data::CHEVRONLEFT,
            IconKind::ChevronRight => data::CHEVRONRIGHT,
            IconKind::ChevronsUpDown => data::CHEVRONSUPDOWN,
            IconKind::Send => data::SEND,
            IconKind::Stop => data::CIRCLE_STOP,
            IconKind::Copy => data::COPY,
            IconKind::Settings => data::SETTINGS,
            IconKind::Search => data::SEARCH,
            IconKind::Plus => data::PLUS,
            IconKind::Close => data::X,
            IconKind::Folder => data::FOLDER,
            IconKind::FolderOpen => data::FOLDER_OPEN,
            IconKind::File => data::FILE,
            IconKind::FileText => data::FILE_TEXT,
            IconKind::Database => data::DATABASE,
            IconKind::Terminal => data::TERMINAL,
            IconKind::SquareTerminal => data::SQUARE_TERMINAL,
            IconKind::Check => data::CHECK,
            IconKind::CheckCheck => data::CHECK_CHECK,
            IconKind::CircleAlert => data::CIRCLE_ALERT,
            IconKind::CircleCheck => data::CIRCLE_CHECK,
            IconKind::CircleX => data::CIRCLE_X,
            IconKind::CircleHelp => data::CIRCLE_QUESTION_MARK,
            IconKind::Info => data::INFO,
            IconKind::TriangleAlert => data::TRIANGLE_ALERT,
            IconKind::Ellipsis => data::ELLIPSIS,
            IconKind::EllipsisVertical => data::ELLIPSIS_VERTICAL,
            IconKind::Pen => data::PEN,
            IconKind::Trash => data::TRASH,
            IconKind::Download => data::DOWNLOAD,
            IconKind::Upload => data::UPLOAD,
            IconKind::Refresh => data::REFRESH_CW,
            IconKind::Play => data::PLAY,
            IconKind::Pause => data::PAUSE,
            IconKind::Spinner => data::LOADER_CIRCLE,
            IconKind::Bot => data::BOT,
            IconKind::User => data::USER,
            IconKind::Menu => data::MENU,
            IconKind::PanelLeft => data::PANEL_LEFT,
            IconKind::PanelLeftClose => data::PANEL_LEFT_CLOSE,
            IconKind::PanelRight => data::PANEL_RIGHT,
            IconKind::Globe => data::GLOBE,
            IconKind::Sun => data::SUN,
            IconKind::Moon => data::MOON,
            IconKind::ExternalLink => data::EXTERNAL_LINK,
            IconKind::Eye => data::EYE,
            IconKind::EyeOff => data::EYE_OFF,
            IconKind::Clock => data::CLOCK,
            IconKind::Paperclip => data::PAPERCLIP,
            IconKind::Image => data::IMAGE,
            IconKind::Maximize => data::MAXIMIZE,
            IconKind::Minimize => data::MINIMIZE,
            IconKind::ArrowUp => data::ARROW_UP,
            IconKind::ArrowDown => data::ARROW_DOWN,
            IconKind::ArrowLeft => data::ARROW_LEFT,
            IconKind::ArrowRight => data::ARROW_RIGHT,
            IconKind::ArrowUpRight => data::ARROW_UP_RIGHT,
            IconKind::Link => data::LINK,
            IconKind::Bell => data::BELL,
            IconKind::BookOpen => data::BOOK_OPEN,
            IconKind::Cpu => data::CPU,
            IconKind::HardDrive => data::HARD_DRIVE,
            IconKind::MemoryStick => data::MEMORY_STICK,
            IconKind::Wrench => data::WRENCH,
            IconKind::Zap => data::ZAP,
            IconKind::Sparkles => data::SPARKLES,
            IconKind::Filter => data::FUNNEL,
        }
    }
}

/// 一个线性图标元素。
///
/// `Icon` 只负责颜色/尺寸；可访问名称由外层按钮或页面提供（纯装饰图标不进入
/// 可访问性树，符合 WCAG 的 decorative image 处理）。
#[derive(IntoElement)]
pub struct Icon {
    kind: IconKind,
    size: f32,
    color: Option<Hsla>,
}

impl Icon {
    /// 使用 DSH 默认控件图标尺寸 16px。
    pub fn new(kind: IconKind) -> Self {
        Self {
            kind,
            size: 16.0,
            color: None,
        }
    }

    /// 图标边长（px）。DSH 流程行为 14px，按钮/菜单为 14–16px。
    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// 显式颜色；不设置时继承当前文本颜色（按钮、菜单等由外层 `text_color` 驱动）。
    pub fn color(mut self, color: impl Into<Hsla>) -> Self {
        self.color = Some(color.into());
        self
    }

    /// 语义图标类型。
    pub fn kind(&self) -> IconKind {
        self.kind
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        GpuiIcon::default()
            .data(self.kind.svg().as_bytes())
            .with_size(px(self.size))
            .when_some(self.color, |icon, color| icon.text_color(color))
    }
}

#[cfg(test)]
mod tests {
    use super::IconKind;
    use std::collections::HashSet;

    #[test]
    fn every_semantic_icon_has_svg_and_unique_source_path() {
        let mut paths = HashSet::new();
        assert_eq!(IconKind::ALL.len(), 69);
        for &kind in IconKind::ALL {
            let svg = kind.svg();
            assert!(svg.starts_with("<svg"), "{kind:?} 必须内嵌 SVG");
            assert!(
                svg.contains("stroke=\"currentColor\""),
                "{kind:?} 必须是 currentColor 线性图标"
            );
            assert!(
                svg.contains("stroke-width=\"2\""),
                "{kind:?} 使用 Lucide 2px 线宽"
            );
            assert!(paths.insert(kind.path()), "{kind:?} 的源路径与其它图标重复");
        }
    }

    #[test]
    fn required_icon_coverage() {
        // 任务要求的 chevron/发送/停止/复制/设置/搜索/加号/关闭/文件夹/文档/
        // 数据库/终端，以及后续 Chat/AppFrame 常用图标。
        let required = [
            IconKind::ChevronDown,
            IconKind::ChevronRight,
            IconKind::Send,
            IconKind::Stop,
            IconKind::Copy,
            IconKind::Settings,
            IconKind::Search,
            IconKind::Plus,
            IconKind::Close,
            IconKind::Folder,
            IconKind::File,
            IconKind::FileText,
            IconKind::Database,
            IconKind::Terminal,
            IconKind::Bot,
            IconKind::User,
            IconKind::PanelLeft,
            IconKind::Spinner,
            IconKind::Paperclip,
        ];
        for kind in required {
            assert!(IconKind::ALL.contains(&kind), "缺少 {kind:?}");
        }
    }

    #[test]
    fn icon_mapping_uses_real_lucide_names() {
        assert_eq!(IconKind::Send.path(), "icons/send.svg");
        assert_eq!(IconKind::Stop.path(), "icons/circle-stop.svg");
        assert_eq!(IconKind::Close.path(), "icons/x.svg");
        assert_eq!(IconKind::Refresh.path(), "icons/refresh-cw.svg");
        assert_eq!(IconKind::Filter.path(), "icons/funnel.svg");
        assert_eq!(IconKind::Spinner.path(), "icons/loader-circle.svg");
        // 图标不使用字符箭头或字体字形。
        for &kind in IconKind::ALL {
            assert!(
                !kind.svg().contains("▾") && !kind.svg().contains("▸"),
                "{kind:?} 不得用字体字符充当图标"
            );
        }
    }
}
