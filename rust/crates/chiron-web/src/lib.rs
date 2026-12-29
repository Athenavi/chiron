//! Chiron 的 Web（wasm32）应用入口与构建骨架。
//!
//! - wasm32 目标下，`#[wasm_bindgen(start)]` 的 `wasm_entry` 在模块实例化时
//!   自动执行：安装 panic hook 与浏览器控制台日志，再启动 gpui-kit 的 Web 平台；
//! - 非 wasm 目标仍可把本 crate 当普通库使用，仅 [`boot`] 初始化 gpui-kit。
//!
//! 页面标题、状态元素 id、构建输出目录名、日志前缀等跨文件字符串集中在 [`config`]。
//! 渲染用的 canvas 由 `gpui_platform_web` 创建并追加到 `document.body`，页面只负责
//! 全视口布局与加载状态提示。

pub mod config;

#[cfg(any(target_arch = "wasm32", test))]
use chiron_ui::{AppShell, Lang, ThemeName};
use gpui_kit::App;

/// 初始应用壳配置，独立于平台入口以便在原生测试中验证构造决策。
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShellSeed {
    pub(crate) theme: ThemeName,
    pub(crate) lang: Lang,
}

/// Web 入口与桌面端保持一致的初始壳：Chiron Dark + 简体中文。
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const SHELL_SEED: ShellSeed = ShellSeed {
    theme: ThemeName::ChironDark,
    lang: Lang::ZhCn,
};

/// 按初始配置创建 `chiron-ui` 的应用壳。
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn shell_from_seed(seed: ShellSeed) -> AppShell {
    AppShell::new(seed.theme, seed.lang)
}

/// 初始化 gpui-kit 的各个层（base / component / assets 中已启用的部分）。
///
/// 必须在打开窗口前调用；非 wasm 的库调用方与 wasm 入口共用。
pub fn boot(cx: &mut App) {
    gpui_kit::init(cx);
}

#[cfg(target_arch = "wasm32")]
mod web {
    use std::borrow::Cow;
    use std::rc::Rc;

    use gpui_kit::web::{CanvasFontFallback, WebBackendPreference, WebPlatform};
    use gpui_kit::{App, AppContext as _, TaskExt as _, TitlebarOptions, WindowOptions};

    use super::{SHELL_SEED, boot, config, shell_from_seed};

    // IBM Plex Sans 是 WebTextSystem 的 system_font_fallback 名称，也是 gpui_kit 的默认
    // 字体族名。网页平台初始字体库为空，必须在打开窗口前注入字体。字体按 SIL OFL 1.1
    // 随 crate 分发，许可文本见 assets/fonts/OFL.txt。
    const FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf");
    const FONT_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf");

    /// 构造与 `gpui_kit::application()` 相同的 WebPlatform 启动路径。
    ///
    /// 唯一区别是显式选择 `EmojiAndCjk` Canvas 回退：gpui-kit 默认的 `Emoji` 策略不会
    /// 为简体中文 AppShell 中的汉字做回退，页面会显示缺字。
    pub(super) fn application() -> gpui_kit::Application {
        let platform = WebPlatform::new_with_backend_and_font_fallback(
            false,
            WebBackendPreference::Auto,
            CanvasFontFallback::EmojiAndCjk,
        );
        gpui_kit::Application::with_platform(Rc::new(platform))
    }

    fn register_fonts(cx: &App) {
        cx.text_system()
            .add_fonts(vec![
                Cow::Borrowed(FONT_REGULAR),
                Cow::Borrowed(FONT_SEMIBOLD),
            ])
            .expect("embedded IBM Plex Sans fonts must load");
    }

    fn window_options() -> WindowOptions {
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(config::PAGE_TITLE.into()),
                ..TitlebarOptions::default()
            }),
            ..WindowOptions::default()
        }
    }

    pub(super) fn run() {
        application()
            .with_assets(gpui_kit::assets::Assets::default())
            .run(|cx| {
                register_fonts(cx);
                boot(cx);
                chiron_ui::init(cx);
                gpui_kit::open_window(window_options(), cx, |_, cx| {
                    cx.new(|_| shell_from_seed(SHELL_SEED))
                })
                .detach_and_log_err(cx);
            });
    }
}

/// 浏览器 (wasm32) 入口：`wasm-bindgen` 生成的 start 函数。
///
/// `gpui_kit::platform::web_init()` 会安装 `console_error_panic_hook` 并把 `log`
/// 接到浏览器控制台；随后启动 Web 平台、初始化组件与 `chiron-ui` 快捷键并打开窗口。
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn wasm_entry() {
    gpui_kit::platform::web_init();
    log::info!(
        "{} {}: {}",
        config::LOG_PREFIX,
        config::APP_NAME,
        config::BOOT_LOG_MESSAGE
    );
    web::run();
}

#[cfg(test)]
mod tests {
    use chiron_ui::{Lang, Msg, ThemeName};

    use super::{SHELL_SEED, ShellSeed, config, shell_from_seed};

    const PAGE: &str = include_str!("../web/index.html");
    const BUILD_SCRIPT: &str = include_str!("../scripts/build-wasm.ps1");

    #[test]
    fn initial_shell_uses_chiron_dark_and_simplified_chinese() {
        assert_eq!(
            SHELL_SEED,
            ShellSeed {
                theme: ThemeName::ChironDark,
                lang: Lang::ZhCn,
            }
        );
        let shell = shell_from_seed(SHELL_SEED);
        assert_eq!(shell.active(), Msg::NavHome);
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(shell.theme().is_dark());
        assert_eq!(shell.lang(), Lang::ZhCn);
    }

    #[test]
    fn index_page_matches_runtime_configuration() {
        assert!(PAGE.contains(&format!("<title>{}</title>", config::PAGE_TITLE)));
        assert!(PAGE.contains(&format!("id=\"{}\"", config::STATUS_ELEMENT_ID)));
        assert!(PAGE.contains(&format!("\"{}\"", config::LOG_PREFIX)));
        assert!(PAGE.contains(&format!("import(\"./{}\")", config::WASM_BINDING_FILE)));
        assert_eq!(
            config::WASM_BINDING_FILE,
            format!("{}.js", config::WASM_ARTIFACT_STEM)
        );
        assert!(!PAGE.contains("gpui-kit 1.0.0"));
    }

    #[test]
    fn page_leaves_canvas_ownership_and_failure_notice_to_platform() {
        // gpui_platform_web 自己创建 canvas 并追加到 body；页面不得预置 canvas 或旧容器。
        assert!(!PAGE.contains("<canvas"));
        assert!(!PAGE.contains("chiron-canvas"));
        assert!(!PAGE.contains("chiron-root"));
        // 平台把 canvas 尺寸设为视口的 100%，body 必须铺满且不能产生滚动条。
        assert!(PAGE.contains("height: 100%"));
        assert!(PAGE.contains("overflow: hidden"));
        // 平台在图形不可用时向 body 追加 <p>；页面只给它可读样式。
        assert!(PAGE.contains("body > p"));
        assert!(!PAGE.contains("getContext"));
        assert!(!PAGE.contains("createElement(\"canvas\")"));
    }

    #[test]
    fn page_reports_wasm_load_failures_before_platform_graphics_start() {
        assert!(PAGE.contains("data-state=\"loading\""));
        assert!(PAGE.contains("await import(\"./"));
        assert!(PAGE.contains("} catch (err)"));
        assert!(PAGE.contains("initializing browser graphics"));
    }

    #[test]
    fn page_hides_loading_notice_after_platform_canvas_appears() {
        // 状态提示只在 wasm 加载阶段可见；平台创建 canvas 后隐藏，不能永久盖住 AppShell 状态栏。
        assert!(PAGE.contains("new MutationObserver"));
        assert!(PAGE.contains("document.querySelector(\"body > canvas\")"));
        assert!(PAGE.contains("status.hidden = true"));
        // 缺省 favicon 请求会制造一条与功能无关的 404/console 错误，页面显式给空图标。
        assert!(PAGE.contains("rel=\"icon\" href=\"data:,\""));
    }

    #[test]
    fn build_script_uses_same_names_as_runtime_config() {
        assert!(BUILD_SCRIPT.contains(&format!("'{0}'", config::WASM_TARGET)));
        assert!(BUILD_SCRIPT.contains(&format!("'{0}'", config::WASM_ARTIFACT_STEM)));
        assert!(BUILD_SCRIPT.contains(&format!("'{0}'", config::BUILD_OUTPUT_DIR_NAME)));
        assert!(BUILD_SCRIPT.contains(&format!("'{0}'", config::INDEX_PAGE_RELATIVE_PATH)));
        assert!(BUILD_SCRIPT.contains(&format!("'{0}'", config::LOG_PREFIX)));
        assert!(!BUILD_SCRIPT.contains("gpui-wasm-spike"));
    }

    #[test]
    fn build_script_keeps_release_flag_as_an_array() {
        // Windows PowerShell 5.1 unrolls a one-element array produced by `if` into a scalar
        // string; `@ProfileArgs` would then splat "--release" character by character and
        // cargo fails with "unexpected argument '-'". Keep the array type.
        assert!(BUILD_SCRIPT.contains("[string[]]$ProfileArgs"));
    }
}
