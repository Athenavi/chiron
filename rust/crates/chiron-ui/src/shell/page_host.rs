//! 独立页面实体宿主：懒创建、事件订阅、主题/语言同步与认证状态桥接。
//!
//! 每个页面仍是自包含的 GPUI 实体；本模块只负责把 `client`、主题、语言与 Shell
//! 导航/认证状态接起来。后续页面接入时在 [`PageHost`] 增加槽位，并在
//! [`AppShell::ensure_active_page`] 中懒创建即可。

use chiron_client::AuthUser;
use gpui_kit::base::StyledExt as _;
use gpui_kit::*;

use crate::chat::{self, ChatFailure, ChatPhase};
use crate::components::{apply_type, color};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_SMALL,
};
use crate::i18n::{Msg, tr};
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
use crate::pages::settings::{SettingsEvent, SettingsPage};
use crate::pages::skills::{SkillFailure, SkillLoad, SkillsPage};
use crate::pages::workbench::WorkbenchPage;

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
}

impl PageHost {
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
    }
}

impl AppShell {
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
            Msg::NavSkills if self.pages.skills.is_none() => self.create_skills_page(cx),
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
        let page = cx.new(|cx| SettingsPage::new(Some(client), theme, lang, cx));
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
        let page = cx.new(|_| LoginPage::new(client, theme, lang));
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
        self.auth_required = true;
        self.auth_user = None;
        self.hydration_serial = self.hydration_serial.wrapping_add(1);
        self.stop_stream();
        self.approval_edit_input = None;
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
        self.pages.login = None;
        self.pages.clear_app_pages();
        self.stop_stream();
        self.approval_edit_input = None;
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

    fn handle_profile_event(&mut self, event: &ProfileEvent, cx: &mut Context<Self>) {
        match event {
            ProfileEvent::LoggedOut { .. } | ProfileEvent::Unauthenticated => {
                self.mark_auth_required(cx);
            }
            ProfileEvent::LogoutFailed { .. } => {
                // 会话仍有效：留在 Profile，由页面继续显示真实失败原因。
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
                self.mark_auth_required(cx);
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
