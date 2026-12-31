//! 独立页面实体宿主：懒创建、事件订阅、主题/语言同步与认证状态桥接。
//!
//! 每个页面仍是自包含的 GPUI 实体；本模块只负责把 `client`、主题、语言与 Shell
//! 导航/认证状态接起来。后续页面接入时在 [`PageHost`] 增加槽位，并在
//! [`AppShell::ensure_active_page`] 中懒创建即可。

use chiron_client::AuthUser;
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::*;

use crate::chat::{self, ChatFailure, ChatPhase};
use crate::components::{Button, ButtonSize, apply_type, color};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_SMALL,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::pages::admin::{AdminEvent, AdminPage};
use crate::pages::agents::{AgentsEvent, AgentsPage};
use crate::pages::billing::BillingPage;
use crate::pages::home::{HomeEvent, HomePage};
use crate::pages::knowledge::{KnowledgeEvent, KnowledgePage};
use crate::pages::login::{LoginEvent, LoginPage};
use crate::pages::market::{MarketEvent, MarketPage};
use crate::pages::media::{MediaEvent, MediaPage};
use crate::pages::memory::{MemoryFailure, MemoryLoad, MemoryPage};
use crate::pages::models::{ModelsEvent, ModelsPage};
use crate::pages::notifications::{NotificationsPage, NotificationsPhase};
use crate::pages::plugins::{PluginsEvent, PluginsPage};
use crate::pages::profile::{ProfileEvent, ProfilePage};
use crate::pages::schema_mismatch::ServerMetaProbe;
use crate::pages::settings::{SettingsEvent, SettingsPage};
use crate::pages::skills::{SkillFailure, SkillLoad, SkillsPage};
use crate::pages::workbench::WorkbenchPage;
use crate::theme::ThemeName;

use super::{AppShell, sync_layout_direction};

/// 一个已创建的页面实体及其事件订阅。
pub(super) struct PageSlot<P: 'static> {
    pub(super) entity: Entity<P>,
    _subscription: Option<Subscription>,
}

impl<P: 'static> PageSlot<P> {
    fn new(entity: Entity<P>, subscription: Option<Subscription>) -> Self {
        Self {
            entity,
            _subscription: subscription,
        }
    }
}

/// AppShell 持有的独立页面实体。显式字段保证类型安全，也方便逐页扩展。
#[derive(Default)]
pub(super) struct PageHost {
    pub(super) home: Option<PageSlot<HomePage>>,
    pub(super) settings: Option<PageSlot<SettingsPage>>,
    pub(super) profile: Option<PageSlot<ProfilePage>>,
    pub(super) billing: Option<PageSlot<BillingPage>>,
    pub(super) workbench: Option<PageSlot<WorkbenchPage>>,
    pub(super) notifications: Option<PageSlot<NotificationsPage>>,
    pub(super) knowledge: Option<PageSlot<KnowledgePage>>,
    pub(super) memory: Option<PageSlot<MemoryPage>>,
    pub(super) skills: Option<PageSlot<SkillsPage>>,
    pub(super) agents: Option<PageSlot<AgentsPage>>,
    pub(super) plugins: Option<PageSlot<PluginsPage>>,
    pub(super) market: Option<PageSlot<MarketPage>>,
    pub(super) models: Option<PageSlot<ModelsPage>>,
    pub(super) admin: Option<PageSlot<AdminPage>>,
    pub(super) media: Option<PageSlot<MediaPage>>,
    pub(super) login: Option<PageSlot<LoginPage>>,
    /// Market 等页面改动了当前用户的 Skills 后置位；Skills 页下次激活时消费一次并刷新。
    /// 不在此事件中直接请求，避免隐藏页网络调用，也避免 render 内重复刷新。
    pub(super) skills_stale: bool,
}

impl PageHost {
    /// Market 成功安装纯数据技能后的缓存失效入口；由真实 `MarketEvent::SkillsChanged` 触发。
    fn on_market_skills_changed(&mut self) {
        self.skills_stale = true;
    }

    /// 仅当 Skills 页是当前激活页且缓存已失效时，消费一次失效标记并返回 `true`。
    fn take_stale_skills_refresh(&mut self, active: Msg) -> bool {
        if active == Msg::NavSkills && self.skills_stale {
            self.skills_stale = false;
            true
        } else {
            false
        }
    }

    fn clear_app_pages(&mut self) {
        self.home = None;
        self.settings = None;
        self.profile = None;
        self.billing = None;
        self.workbench = None;
        self.notifications = None;
        self.knowledge = None;
        self.memory = None;
        self.skills = None;
        self.agents = None;
        self.plugins = None;
        self.market = None;
        self.models = None;
        self.admin = None;
        self.media = None;
        self.skills_stale = false;
    }
}

impl AppShell {
    /// 首次渲染时启动一次真实 `/v1/meta` 探测；没有 client 的静态壳不探测。
    pub(super) fn ensure_server_meta_probe(&mut self, cx: &mut Context<Self>) {
        if self.server_meta_started || self.client.is_none() {
            return;
        }
        self.server_meta_started = true;
        self.start_server_meta_probe(cx);
    }

    /// 重新读取真实 `/v1/meta`。
    ///
    /// 重试时保留上次结果，避免协议不兼容页在等待回包期间丢失已经展示的版本信息；
    /// `server_meta_refreshing` 驱动按钮禁用与“正在读取”提示。迟到回包按 serial 丢弃。
    pub(super) fn start_server_meta_probe(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            self.server_meta = ServerMetaProbe::Unavailable {
                message: "no client is attached".to_owned(),
            };
            cx.notify();
            return;
        };
        self.server_meta_serial = self.server_meta_serial.wrapping_add(1);
        let serial = self.server_meta_serial;
        self.server_meta_refreshing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = client.server_meta().await;
            let _ = this.update(cx, |shell, cx| {
                if shell.server_meta_serial != serial {
                    return;
                }
                shell.server_meta_refreshing = false;
                shell.apply_server_meta_probe(ServerMetaProbe::from_result(result));
                cx.notify();
            });
        })
        .detach();
    }

    /// 应用一次真实探测结果。
    ///
    /// 明确不兼容 → 阻塞；明确兼容 → 解除；无法探测（Unavailable）不会解除已确认的阻塞，
    /// 避免一次网络失败把不兼容服务器当成可用。
    pub(super) fn apply_server_meta_probe(&mut self, probe: ServerMetaProbe) {
        match &probe {
            ServerMetaProbe::Incompatible { .. } => self.schema_blocked = true,
            ServerMetaProbe::Compatible(_) => self.schema_blocked = false,
            ServerMetaProbe::Loading | ServerMetaProbe::Unavailable { .. } => {}
        }
        self.server_meta = probe;
    }

    /// 在未认证根视图里打开真实 Settings 页（连接配置/更新区块不依赖登录态）。
    pub(super) fn open_pre_auth_settings(&mut self) -> bool {
        if self.client.is_none() {
            return false;
        }
        self.auth_settings_open = true;
        self.close_palette();
        true
    }

    /// 关闭预认证设置并丢弃该页面实体（避免隐藏页继续发请求/回事件）。
    pub(super) fn close_pre_auth_settings(&mut self) {
        self.auth_settings_open = false;
        self.pages.settings = None;
    }

    /// 未认证根视图中的 Settings 容器：顶部一个关闭动作，下面是真实 SettingsPage。
    pub(super) fn pre_auth_settings_root(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.pages.settings.is_none() {
            self.create_settings_page(cx);
        }
        let Some(settings) = self.pages.settings.as_ref().map(|slot| slot.entity.clone()) else {
            self.auth_settings_open = false;
            return self.auth_placeholder();
        };
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .id("chiron-auth-settings-root")
            .accessibility_id("chiron-auth-settings-root")
            .v_flex()
            .size_full()
            .min_h_0()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .flex_none()
                    .w_full()
                    .px(px(16.0))
                    .py(px(10.0))
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(tr(lang, Msg::NavSettings)),
                    )
                    .child(
                        Button::ghost("auth-settings-close", palette)
                            .label(tr(lang, Msg::Close))
                            .icon(IconKind::Close)
                            .size(ButtonSize::Sm)
                            .accessibility_id("auth-settings-close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_pre_auth_settings();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_hidden()
                    .child(settings),
            )
            .into_any_element()
    }

    /// 未认证根视图中的 Welcome 页（真实状态 + 登录/重试/设置动作）。
    pub(super) fn auth_welcome_root(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        div()
            .id("chiron-auth-welcome")
            .accessibility_id("chiron-auth-welcome")
            .v_flex()
            .size_full()
            .min_h_0()
            .bg(color(palette.bg.base))
            .child(self.welcome_page(cx))
            .into_any_element()
    }

    /// 协议不兼容的整页阻塞视图：不显示侧栏/Header，也不暴露任何普通页面或命令面板。
    /// 设置入口会切到 [`Self::pre_auth_settings_root`]（改变连接后可重试）。
    pub(super) fn schema_mismatch_root(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        div()
            .id("chiron-schema-mismatch-root")
            .accessibility_id("chiron-schema-mismatch-root")
            .v_flex()
            .size_full()
            .min_h_0()
            .bg(color(palette.bg.base))
            .child(self.schema_mismatch_page(cx))
            .into_any_element()
    }

    /// 进入真实页面时懒创建对应实体；静态壳（无 client）仍走原有本地回退。
    pub(super) fn ensure_active_page(&mut self, cx: &mut Context<Self>) {
        if self.auth_required {
            return;
        }
        match self.active {
            Msg::NavHome if self.pages.home.is_none() => self.create_home_page(cx),
            Msg::NavSettings if self.pages.settings.is_none() => self.create_settings_page(cx),
            Msg::NavProfile if self.pages.profile.is_none() => self.create_profile_page(cx),
            Msg::NavBilling if self.pages.billing.is_none() => self.create_billing_page(cx),
            Msg::NavWorkbench if self.pages.workbench.is_none() => {
                self.create_workbench_page(cx);
            }
            Msg::NavNotifications if self.pages.notifications.is_none() => {
                self.create_notifications_page(cx);
            }
            Msg::NavKnowledge if self.pages.knowledge.is_none() => {
                self.create_knowledge_page(cx);
            }
            Msg::NavMemory if self.pages.memory.is_none() => self.create_memory_page(cx),
            Msg::NavSkills => {
                if self.pages.skills.is_none() {
                    // 首次创建会通过 SkillsPage::ensure_loaded 读取真实列表，无需重复刷新。
                    self.pages.skills_stale = false;
                    self.create_skills_page(cx);
                } else if self.pages.take_stale_skills_refresh(self.active) {
                    // 只消费一次失效标记；后续 render 不会再次请求，除非又有真实写入事件。
                    if let Some(slot) = self.pages.skills.as_ref() {
                        let page = slot.entity.clone();
                        page.update(cx, |page, cx| {
                            page.refresh(cx);
                            cx.notify();
                        });
                    }
                    cx.notify();
                }
            }
            Msg::NavAgents if self.pages.agents.is_none() => self.create_agents_page(cx),
            Msg::NavPlugins if self.pages.plugins.is_none() => self.create_plugins_page(cx),
            Msg::NavMarket if self.pages.market.is_none() => self.create_market_page(cx),
            Msg::NavModels if self.pages.models.is_none() => self.create_models_page(cx),
            Msg::NavAdmin if self.pages.admin.is_none() => self.create_admin_page(cx),
            Msg::NavMedia if self.pages.media.is_none() => self.create_media_page(cx),
            _ => {}
        }
    }

    /// 认证主体确定后预加载偏好（由隐藏的 SettingsPage 通过真实 `get_preferences` 驱动），
    /// 让主题/语言在进入 Settings 之前就与账号级偏好对齐。
    pub(super) fn preload_authenticated_pages(&mut self, cx: &mut Context<Self>) {
        if self.auth_required || self.client.is_none() {
            return;
        }
        if self.pages.settings.is_none() && (self.auth_user.is_some() || self.chat.user().is_some())
        {
            self.create_settings_page(cx);
        }
    }

    /// 是否有已认证身份可用于读取/写入偏好。
    ///
    /// 认证前不创建 SettingsPage，避免把未认证的 `get_preferences` 401 误当成
    /// “需要重新登录”并打断启动 hydration。
    fn preferences_identity_ready(&self) -> bool {
        self.client.is_some()
            && !self.auth_required
            && (self.auth_user.is_some() || self.chat.user().is_some())
    }

    /// 顶栏/侧栏/静态 Settings 共用：取得唯一的偏好页面实体（按需创建）。
    fn ensure_settings_preferences_page(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SettingsPage>> {
        if self.pages.settings.is_none() {
            if !self.preferences_identity_ready() {
                return None;
            }
            self.create_settings_page(cx);
        }
        self.pages.settings.as_ref().map(|slot| slot.entity.clone())
    }

    /// 顶栏/侧栏/静态 Settings 的统一主题请求。
    ///
    /// - 有真实 client：交给 SettingsPage 的单一保存状态机（含加载排队、令牌竞态、
    ///   失败回滚、服务端确认后回写 Shell/全部页面）。
    /// - 无 client（静态/离线演示壳）：保持本地切换，不伪造持久化。
    /// - 有 client 但身份尚未就绪：忽略，绝不先本地改后被服务端偏好覆盖。
    pub fn request_theme_preference(&mut self, theme: ThemeName, cx: &mut Context<Self>) -> bool {
        if self.client.is_none() {
            self.set_theme(theme);
            return true;
        }
        let Some(page) = self.ensure_settings_preferences_page(cx) else {
            return false;
        };
        page.update(cx, |page, cx| page.request_theme(theme, cx));
        true
    }

    /// 顶栏/侧栏/静态 Settings 的统一语言请求；规则同 [`Self::request_theme_preference`]。
    pub fn request_language_preference(&mut self, language: Lang, cx: &mut Context<Self>) -> bool {
        if self.client.is_none() {
            self.set_lang(language);
            sync_layout_direction(language, cx);
            return true;
        }
        let Some(page) = self.ensure_settings_preferences_page(cx) else {
            return false;
        };
        page.update(cx, |page, cx| page.request_language(language, cx));
        true
    }

    fn create_home_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| HomePage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &HomeEvent, cx| {
                shell.handle_home_event(event, cx);
            },
        );
        self.pages.home = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_settings_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh.name;
        let lang = self.lang;
        let connection_source = self.connection_settings_source.clone();
        let page = cx.new(|cx| {
            SettingsPage::new_with_connection(Some(client), theme, lang, connection_source, cx)
        });
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &SettingsEvent, cx| {
                shell.handle_settings_event(event, cx);
            },
        );
        self.pages.settings = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_profile_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh.name;
        let lang = self.lang;
        let page = cx.new(|_| ProfilePage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &ProfileEvent, cx| {
                shell.handle_profile_event(event, cx);
            },
        );
        self.pages.profile = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_billing_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| BillingPage::with_client(client, theme, lang));
        // BillingPage 只暴露 controller/getter，没有 EventEmitter；仍保留槽位由
        // ensure_loaded/render 驱动真实数据加载。
        self.pages.billing = Some(PageSlot::new(page, None));
    }

    fn create_workbench_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| WorkbenchPage::new(Some(client), theme, lang));
        // WorkbenchPage 只读工作区数据，无 EventEmitter；首次渲染自动加载。
        self.pages.workbench = Some(PageSlot::new(page, None));
    }

    fn create_notifications_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let palette = self.dsh.palette;
        let lang = self.lang;
        let page = cx.new(|_| NotificationsPage::new(Some(client), palette, lang));
        // 该页没有 EventEmitter：观察其状态变化以驱动侧栏未读徽标，并在
        // 401/Unauthenticated 时进入 Shell 的登录视图。
        let observer = cx.observe(
            &page,
            |shell: &mut AppShell, page: Entity<NotificationsPage>, cx| {
                let phase = page.read(cx).state().phase.clone();
                if matches!(phase, NotificationsPhase::Unauthenticated) {
                    shell.mark_auth_required(cx);
                } else {
                    cx.notify();
                }
            },
        );
        self.pages.notifications = Some(PageSlot::new(page, Some(observer)));
    }

    fn create_knowledge_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| KnowledgePage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &KnowledgeEvent, cx| match event {
                KnowledgeEvent::Unauthenticated => shell.mark_auth_required(cx),
                KnowledgeEvent::SelectionChanged { .. } => cx.notify(),
            },
        );
        self.pages.knowledge = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_memory_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| MemoryPage::new(client, theme, lang));
        // MemoryPage 不发射事件；观察真实控制器的未认证状态并交给 Shell 登录流程。
        let observer = cx.observe(
            &page,
            |shell: &mut AppShell, page: Entity<MemoryPage>, cx| {
                if matches!(
                    page.read(cx).controller().phase(),
                    MemoryLoad::Failed(MemoryFailure::Unauthenticated)
                ) {
                    shell.mark_auth_required(cx);
                }
            },
        );
        self.pages.memory = Some(PageSlot::new(page, Some(observer)));
    }

    fn create_skills_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| SkillsPage::new(client, theme, lang));
        // SkillsPage 不发射事件；观察真实控制器的未认证状态并交给 Shell 登录流程。
        let observer = cx.observe(
            &page,
            |shell: &mut AppShell, page: Entity<SkillsPage>, cx| {
                if matches!(
                    page.read(cx).controller().phase(),
                    SkillLoad::Failed(SkillFailure::Unauthenticated)
                ) {
                    shell.mark_auth_required(cx);
                }
            },
        );
        // 新建页面会走首次真实加载，不需要再次消费旧的缓存失效标记。
        self.pages.skills_stale = false;
        self.pages.skills = Some(PageSlot::new(page, Some(observer)));
    }

    fn create_agents_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| AgentsPage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &AgentsEvent, cx| match event {
                AgentsEvent::Unauthenticated => shell.mark_auth_required(cx),
                AgentsEvent::SessionCreated => shell.refresh_chat_sessions_from_agent(cx),
            },
        );
        self.pages.agents = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_plugins_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let palette = self.dsh.palette;
        let lang = self.lang;
        let page = cx.new(|_| PluginsPage::new(Some(client), palette, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &PluginsEvent, cx| match event {
                PluginsEvent::Unauthenticated => shell.mark_auth_required(cx),
            },
        );
        self.pages.plugins = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_market_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh.name;
        let lang = self.lang;
        let page = cx.new(|_| MarketPage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &MarketEvent, cx| match event {
                MarketEvent::Unauthenticated => shell.mark_auth_required(cx),
                MarketEvent::SkillsChanged => {
                    shell.pages.on_market_skills_changed();
                    cx.notify();
                }
            },
        );
        self.pages.market = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_models_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh.name;
        let lang = self.lang;
        let page = cx.new(|_| ModelsPage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &ModelsEvent, cx| {
                shell.handle_models_event(event, cx);
            },
        );
        self.pages.models = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_admin_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh.name;
        let lang = self.lang;
        let page = cx.new(|_| AdminPage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &AdminEvent, cx| match event {
                AdminEvent::Unauthenticated => shell.mark_auth_required(cx),
            },
        );
        self.pages.admin = Some(PageSlot::new(page, Some(subscription)));
    }

    fn create_media_page(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let theme = self.dsh;
        let lang = self.lang;
        let page = cx.new(|_| MediaPage::new(client, theme, lang));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &MediaEvent, cx| match event {
                MediaEvent::Unauthenticated => shell.mark_auth_required(cx),
            },
        );
        self.pages.media = Some(PageSlot::new(page, Some(subscription)));
    }

    /// 登录页在未认证时挂载到 AppFrame 根视图（完整页面，不带侧栏/Header）。
    pub(super) fn ensure_login_page(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<Entity<LoginPage>> {
        if let Some(slot) = self.pages.login.as_ref() {
            return Some(slot.entity.clone());
        }
        let client = self.client.clone()?;
        let theme = self.dsh;
        let lang = self.lang;
        let disable_local_owner = self.disable_local_owner_login;
        let page =
            cx.new(|_| LoginPage::with_client_options(client, theme, lang, !disable_local_owner));
        let subscription = cx.subscribe(
            &page,
            |shell: &mut AppShell, _page, event: &LoginEvent, cx| {
                shell.handle_login_event(event, cx);
            },
        );
        let entity = page.clone();
        self.pages.login = Some(PageSlot::new(page, Some(subscription)));
        Some(entity)
    }

    /// 当前主题/语言变化后，把新值写给已存在的实体页面；未创建的页面在懒创建时
    /// 直接使用 Shell 的当前值。SettingsPage 的已确认值只由它自己的事件驱动。
    pub(super) fn sync_page_theme_lang(&mut self, cx: &mut Context<Self>) {
        let theme = self.dsh;
        let lang = self.lang;

        if let Some(slot) = self.pages.home.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = false;
                if page.theme().name != theme.name {
                    page.set_theme(theme);
                    changed = true;
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.profile.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme(theme.name);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.billing.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.dsh_theme().name != theme.name;
                if changed {
                    page.set_theme(theme);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.workbench.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.palette() != theme.palette;
                if changed {
                    page.set_theme(theme);
                }
                if page.state().lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.notifications.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.palette() != theme.palette;
                if changed {
                    page.set_palette(theme.palette);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.knowledge.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme(theme);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.memory.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.theme().name != theme.name;
                if changed {
                    page.set_theme(theme);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.skills.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.theme().name != theme.name;
                if changed {
                    page.set_theme(theme);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.plugins.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.palette() != theme.palette;
                if changed {
                    page.set_palette(theme.palette);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.agents.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme_name(theme.name);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.market.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme(theme.name);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.models.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme(theme.name);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.admin.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.set_theme(theme.name);
                changed |= page.set_lang(lang);
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.media.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.theme().name != theme.name;
                if changed {
                    page.set_theme(theme);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
        if let Some(slot) = self.pages.login.as_ref() {
            let page = slot.entity.clone();
            page.update(cx, |page, cx| {
                let mut changed = page.theme().name != theme.name;
                if changed {
                    page.set_theme(theme);
                }
                if page.lang() != lang {
                    page.set_lang(lang);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
        }
    }

    /// 根级未认证视图：挂载完整登录实体；正常运行时由 Shell 在未认证时调用。
    pub(super) fn auth_root(&self, login: Entity<LoginPage>) -> AnyElement {
        div()
            .id("chiron-auth-root")
            .accessibility_id("chiron-auth-root")
            .v_flex()
            .size_full()
            .min_h_0()
            .bg(color(self.dsh.palette.bg.base))
            .child(login)
            .into_any_element()
    }

    /// LoginPage 不可创建（例如无 client 的静态壳）时的解释性未登录视图；不伪造登录表单。
    pub(super) fn auth_placeholder(&self) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .id("chiron-auth-required")
            .accessibility_id("chiron-auth-required")
            .v_flex()
            .size_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .items_center()
                    .w_full()
                    .max_w(px(420.0))
                    .min_w_0()
                    .gap(px(12.0))
                    .p(px(24.0))
                    .rounded(px(DSH_RADIUS_XL))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.layer_1))
                    .child(
                        div()
                            .size(px(44.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_LG))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                Icon::new(IconKind::User)
                                    .size(22.0)
                                    .color(color(palette.label.secondary)),
                            ),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(tr(lang, Msg::SignIn)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(tr(lang, Msg::ChatAuthRequired)),
                    ),
            )
            .into_any_element()
    }

    /// 仅清理已认证 UI/会话缓存，不在内部触发重绘；供登录页/页面事件与测试复用。
    pub(super) fn require_authentication_state(&mut self) {
        // 已登录过再掉线（401/登出）时直接回登录页；首次无会话仍先展示 Welcome。
        if self.auth_user.is_some() || self.chat.user().is_some() {
            self.welcome_dismissed = true;
        }
        self.auth_settings_open = false;
        self.auth_required = true;
        self.auth_user = None;
        self.hydration_serial = self.hydration_serial.wrapping_add(1);
        self.stop_stream();
        self.approval_edit_input = None;
        self.session_rename_input = None;
        self.input_state = None;
        self._input_subscription = None;
        self.input_placeholder_lang = None;
        self.pending_input_clear = false;
        self.pages.clear_app_pages();
        self.chat.clear_authentication();
        self.close_palette();
    }

    /// 会话语义已结束（登出/401）：清缓存、丢弃未挂起请求并进入根级登录视图。
    pub fn mark_auth_required(&mut self, cx: &mut Context<Self>) {
        self.require_authentication_state();
        cx.notify();
    }

    /// 登录成功/已有会话恢复：记录真实用户、丢弃登录实体并重新 hydration Chat。
    pub fn mark_authenticated(&mut self, user: AuthUser, cx: &mut Context<Self>) {
        self.auth_required = false;
        self.auth_user = Some(user);
        self.auth_settings_open = false;
        self.welcome_dismissed = true;
        self.pages.login = None;
        self.pages.clear_app_pages();
        self.stop_stream();
        self.approval_edit_input = None;
        self.session_rename_input = None;
        self.input_state = None;
        self._input_subscription = None;
        self.input_placeholder_lang = None;
        self.pending_input_clear = false;
        self.chat = crate::chat::ChatState::loading();
        self.select(Msg::NavChat);
        self.close_palette();
        self.hydration_started = true;
        self.start_hydration(cx);
        cx.notify();
    }

    fn handle_home_event(&mut self, event: &HomeEvent, cx: &mut Context<Self>) {
        let session_id = match event {
            HomeEvent::OpenSession { session_id } | HomeEvent::SessionCreated { session_id } => {
                session_id.clone()
            }
        };
        self.open_or_refresh_chat_session(session_id, cx);
    }

    /// 把 Profile 成功更新后的真实用户同步到 Shell 当前用户与 Chat 用户缓存。
    ///
    /// 不改变登录态、页面槽位、选中导航或在途 Chat 动作；仅更新用户缓存。
    fn apply_profile_updated(&mut self, user: AuthUser) {
        self.auth_user = Some(user.clone());
        self.chat.update_user(user);
    }

    fn handle_profile_event(&mut self, event: &ProfileEvent, cx: &mut Context<Self>) {
        match event {
            ProfileEvent::LoggedOut { .. } | ProfileEvent::Unauthenticated => {
                self.mark_auth_required(cx);
            }
            ProfileEvent::LogoutFailed { .. } => {
                // 会话仍有效：留在 Profile，由页面继续显示真实失败原因。
                cx.notify();
            }
            ProfileEvent::ProfileUpdated { user } => {
                // 显示名/口令更新成功：同步 Shell 与 Chat 的真实用户，不切页、不改登录态。
                self.apply_profile_updated(user.clone());
                cx.notify();
            }
        }
    }

    fn handle_settings_event(&mut self, event: &SettingsEvent, cx: &mut Context<Self>) {
        match event {
            SettingsEvent::PreferencesLoaded { theme, language }
            | SettingsEvent::PreferencesSaved { theme, language } => {
                self.set_theme(*theme);
                self.set_lang(*language);
                sync_layout_direction(*language, cx);
                self.sync_page_theme_lang(cx);
                cx.notify();
            }
            SettingsEvent::AuthRequired => {
                if self.auth_required && self.auth_settings_open {
                    // 预认证设置页是用户从 Welcome/协议不兼容页主动打开的；其偏好读取
                    // 401 是预期结果，不能把页面自己清掉。连接/更新区块仍可真实工作。
                    cx.notify();
                } else {
                    self.mark_auth_required(cx);
                }
            }
        }
    }

    fn handle_login_event(&mut self, event: &LoginEvent, cx: &mut Context<Self>) {
        match event {
            LoginEvent::SignedIn { user, .. } | LoginEvent::ContinueToChat(user) => {
                self.mark_authenticated(user.clone(), cx);
            }
            LoginEvent::SignedOut => {
                // 当前实体就是 LoginPage：保留它，只丢弃旧会话/页面并维持登录视图。
                self.require_authentication_state();
                cx.notify();
            }
        }
    }

    fn handle_models_event(&mut self, event: &ModelsEvent, cx: &mut Context<Self>) {
        match event {
            ModelsEvent::Unauthenticated => self.mark_auth_required(cx),
        }
    }

    /// Home 的“打开/创建会话”事件：若 Chat 列表已包含则直接切换；否则先做真实
    /// hydration，成功后由 [`AppShell::open_chat_session`] 再切页并加载消息。
    fn open_or_refresh_chat_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.auth_required {
            return;
        }
        if self.open_chat_session(&session_id, cx) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.stop_stream();
        self.chat.begin_hydration();
        self.hydration_serial = self.hydration_serial.wrapping_add(1);
        let serial = self.hydration_serial;
        self.pending_input_clear = false;
        self.hydration_started = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::hydrate(client.as_ref()).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.hydration_serial != serial {
                    return;
                }
                shell.chat.apply_hydration(outcome);
                shell.auth_user = shell.chat.user().cloned();
                if matches!(
                    shell.chat.phase(),
                    ChatPhase::Failed(ChatFailure::Unauthenticated)
                ) {
                    shell.mark_auth_required(cx);
                    return;
                }
                if matches!(shell.chat.phase(), ChatPhase::Ready) {
                    // 列表刷新成功但目标 id 不在真实结果里时，不伪造选中/跳转。
                    if !shell.open_chat_session(&session_id, cx) {
                        cx.notify();
                    }
                } else {
                    // 刷新失败：切到 Chat，由现有真实错误与重试态解释。
                    shell.select(Msg::NavChat);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        AuthUser, ClientError, CreateSkillRequest, MarketEntry, MarketKind,
        MarketPage as MarketCatalogPage, MarketQuery, Skill, SkillPage, SkillQuery,
        UpdateSkillRequest,
    };

    use super::PageHost;
    use crate::i18n::{Lang, Msg};
    use crate::pages::market::{MarketController, MarketFailure, MarketFuture, MarketSource};
    use crate::pages::skills::{
        SkillController, SkillDataSource, SkillFailure, SkillFuture, SkillLoad,
    };
    use crate::shell::AppShell;
    use crate::theme::ThemeName;

    /// 真实 Skills/Market 数据源共用的最小 fake 后端：记录调用并持有当前列表。
    struct FakeSkillsBackend {
        skills: Mutex<Vec<Skill>>,
        skill_list_calls: AtomicUsize,
        market_catalog_calls: AtomicUsize,
        install_calls: Mutex<Vec<String>>,
    }

    impl FakeSkillsBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                skills: Mutex::new(vec![
                    skill("skill_release", "发布检查清单", true),
                    skill("skill_visual", "视觉验收助手", false),
                ]),
                skill_list_calls: AtomicUsize::new(0),
                market_catalog_calls: AtomicUsize::new(0),
                install_calls: Mutex::new(Vec::new()),
            })
        }

        fn skill_count(&self) -> usize {
            self.skills.lock().expect("skills").len()
        }

        fn skill_list_calls(&self) -> usize {
            self.skill_list_calls.load(Ordering::SeqCst)
        }

        fn market_catalog_calls(&self) -> usize {
            self.market_catalog_calls.load(Ordering::SeqCst)
        }

        fn install_calls(&self) -> Vec<String> {
            self.install_calls.lock().expect("install calls").clone()
        }
    }

    fn skill(id: &str, name: &str, enabled: bool) -> Skill {
        Skill {
            id: id.to_owned(),
            name: name.to_owned(),
            description: "Skill description".to_owned(),
            instructions: "Follow these instructions.".to_owned(),
            source: "manual".to_owned(),
            tags: vec!["test".to_owned()],
            enabled,
            created_at: 10,
            updated_at: 10,
        }
    }

    fn new_code_review_skill() -> Skill {
        Skill {
            id: "skill_market_code_review".to_owned(),
            name: "Code Review".to_owned(),
            description: "Review a change for correctness.".to_owned(),
            instructions: "Review the change for correctness and missing tests.".to_owned(),
            source: "manual".to_owned(),
            tags: vec!["review".to_owned(), "rust".to_owned()],
            enabled: false,
            created_at: 20,
            updated_at: 20,
        }
    }

    impl SkillDataSource for FakeSkillsBackend {
        fn resolve_user(&self) -> SkillFuture<'_, Result<AuthUser, ClientError>> {
            Box::pin(async { Ok(AuthUser::default()) })
        }

        fn list_skills(
            &self,
            query: SkillQuery,
        ) -> SkillFuture<'_, Result<SkillPage, ClientError>> {
            self.skill_list_calls.fetch_add(1, Ordering::SeqCst);
            let all = self.skills.lock().expect("skills").clone();
            let offset = query.offset as usize;
            let limit = query.limit as usize;
            let items = all.iter().skip(offset).take(limit).cloned().collect();
            let page = SkillPage {
                items,
                total: all.len() as u64,
                limit: query.limit,
                offset: query.offset,
            };
            Box::pin(async move { Ok(page) })
        }

        fn create_skill(
            &self,
            _request: CreateSkillRequest,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            unsupported_skill()
        }

        fn update_skill(
            &self,
            _id: String,
            _request: UpdateSkillRequest,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            unsupported_skill()
        }

        fn set_skill_enabled(
            &self,
            _id: String,
            _enabled: bool,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            unsupported_skill()
        }

        fn delete_skill(&self, _id: String) -> SkillFuture<'_, Result<(), ClientError>> {
            Box::pin(async {
                Err(ClientError::Unsupported(
                    "delete is not exercised by this test".to_owned(),
                ))
            })
        }
    }

    fn unsupported_skill() -> SkillFuture<'static, Result<Skill, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "skill mutation is not exercised by this test".to_owned(),
            ))
        })
    }

    impl MarketSource for FakeSkillsBackend {
        fn list_catalog(
            &self,
            _query: MarketQuery,
        ) -> MarketFuture<'_, Result<MarketCatalogPage, ClientError>> {
            self.market_catalog_calls.fetch_add(1, Ordering::SeqCst);
            let page = MarketCatalogPage {
                items: vec![MarketEntry {
                    id: "code-review".to_owned(),
                    name: "Code Review".to_owned(),
                    description: "Review a change for correctness.".to_owned(),
                    version: "1.0.0".to_owned(),
                    kind: MarketKind::Skill,
                    tags: vec!["review".to_owned()],
                    instructions: Some(
                        "Review the change for correctness and missing tests.".to_owned(),
                    ),
                    checksum: Some(format!("sha256:{}", "a".repeat(64))),
                    installable: true,
                }],
                total: 1,
                limit: 20,
                offset: 0,
            };
            Box::pin(async move { Ok(page) })
        }

        fn install_skill(&self, id: String) -> MarketFuture<'_, Result<Skill, ClientError>> {
            self.install_calls
                .lock()
                .expect("install calls")
                .push(id.clone());
            let mut skills = self.skills.lock().expect("skills");
            let installed =
                if id == "code-review" && !skills.iter().any(|item| item.name == "Code Review") {
                    let installed = new_code_review_skill();
                    skills.push(installed.clone());
                    installed
                } else {
                    new_code_review_skill()
                };
            Box::pin(async move { Ok(installed) })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    /// 执行 SkillsPage::refresh 对应的真实 controller 刷新链路。
    fn load_skills(controller: &mut SkillController, backend: &Arc<FakeSkillsBackend>) {
        let generation = controller.begin_refresh();
        let result = block_on(backend.list_skills(controller.query(0)))
            .map_err(|error| SkillFailure::from_client_error(&error));
        controller.apply_list(generation, 0, result);
    }

    fn load_market(controller: &mut MarketController, backend: &Arc<FakeSkillsBackend>) {
        let generation = controller.begin_refresh().expect("catalog refresh");
        let result = block_on(backend.list_catalog(controller.query(0)))
            .map_err(|error| MarketFailure::from_client_error(&error));
        controller.apply_list(generation, 0, result);
    }

    #[test]
    fn market_skills_changed_invalidates_cached_skills_and_navigation_refreshes_once() {
        let backend = FakeSkillsBackend::new();

        // Skills 页先真实加载 2 条并留在 PageHost 的实体槽位中（这里用同一个控制器模拟）。
        let mut skills = SkillController::new(backend.clone());
        load_skills(&mut skills, &backend);
        assert_eq!(skills.phase(), SkillLoad::Ready);
        assert_eq!(skills.items().len(), 2);
        assert_eq!(backend.skill_list_calls(), 1);

        // Market 通过真实数据源/控制器安装 code-review；后端 Skills 变为 3 条。
        let mut market = MarketController::new(backend.clone());
        load_market(&mut market, &backend);
        assert_eq!(backend.market_catalog_calls(), 1);
        assert!(market.open_detail("code-review"));
        let (epoch, id) = market
            .begin_install("code-review")
            .expect("installable entry");
        let result = block_on(backend.install_skill(id.clone()))
            .map_err(|error| MarketFailure::from_client_error(&error));
        assert_eq!(market.apply_install(epoch, &id, result), None);
        assert!(market.installed_skill().is_some());
        assert_eq!(backend.install_calls(), vec!["code-review".to_owned()]);
        assert_eq!(backend.skill_count(), 3);
        assert_eq!(skills.items().len(), 2, "cached Skills page is still old");

        // 与 PageHost 的 Market 订阅使用同一入口；未激活 Skills 时不发隐藏页请求。
        let mut host = PageHost::default();
        host.on_market_skills_changed();
        assert!(!host.take_stale_skills_refresh(Msg::NavMarket));
        assert_eq!(skills.items().len(), 2);
        assert_eq!(backend.skill_list_calls(), 1);

        // 再次显示 Skills 时只消费一次失效标记；PageHost 会调用 SkillsPage::refresh，
        // 后者就是上面的真实 controller 刷新链路。
        assert!(host.take_stale_skills_refresh(Msg::NavSkills));
        load_skills(&mut skills, &backend);
        assert_eq!(
            backend.skill_list_calls(),
            2,
            "exactly one new list request"
        );
        assert_eq!(skills.phase(), SkillLoad::Ready);
        assert_eq!(skills.items().len(), 3);
        assert!(
            skills
                .items()
                .iter()
                .any(|skill| skill.name == "Code Review" && !skill.enabled),
            "the newly installed disabled skill must be visible after navigation"
        );

        // 同一 render 的后续 ensure_active_page 或下一次无事件 render 不得再次请求。
        assert!(!host.take_stale_skills_refresh(Msg::NavSkills));
        assert_eq!(backend.skill_list_calls(), 2, "no render refresh loop");
    }

    #[test]
    fn profile_updated_syncs_auth_user_and_chat_user_without_changing_page() {
        let mut shell = AppShell::new(ThemeName::ChironDark, Lang::EnUs);
        let old = AuthUser {
            id: "user-42".to_owned(),
            name: "Ada Old".to_owned(),
            nickname: Some("Ada Old".to_owned()),
            ..AuthUser::default()
        };
        shell.chat.update_user(old.clone());

        let updated = AuthUser {
            id: "user-42".to_owned(),
            email: "ada@example.com".to_owned(),
            name: "Ada New".to_owned(),
            nickname: Some("Ada New".to_owned()),
            role: "owner".to_owned(),
            ..AuthUser::default()
        };
        shell.apply_profile_updated(updated.clone());

        assert_eq!(shell.auth_user(), Some(&updated));
        assert_eq!(
            shell.chat_state().user(),
            Some(&updated),
            "Chat's cached user must be replaced so later hydration cannot restore the old name"
        );
        assert_ne!(shell.chat_state().user(), Some(&old));
        assert_eq!(
            shell.active(),
            Msg::NavHome,
            "a profile update must not switch the active page"
        );

        // 口令修改成功后同样会发 ProfileUpdated；再次应用真实用户时两处缓存一起更新。
        let changed = AuthUser {
            must_change_password: Some(false),
            password_set: Some(true),
            ..updated.clone()
        };
        shell.apply_profile_updated(changed.clone());
        assert_eq!(shell.auth_user(), Some(&changed));
        assert_eq!(shell.chat_state().user(), Some(&changed));
    }
}
