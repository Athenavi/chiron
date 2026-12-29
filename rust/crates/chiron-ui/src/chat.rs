//! Chat 页的会话状态机与 `chiron-client` 异步结果映射。
//!
//! 本模块不依赖 gpui：[`AppShell`](crate::AppShell) 只负责把 `hydrate` /
//! `create_session` 返回的 future 交给 `cx.spawn`，完成后在 UI 线程用 `this.update`
//! 把结果写入 [`ChatState`]。因此加载、空列表、失败重试、新建与选中都能在无窗口测试中
//! 完整覆盖，也不会在 `render` 中重复发请求。

use chiron_client::{AuthUser, ChironClient, ClientError, CreateSessionRequest, SessionSummary};

use crate::i18n::Msg;

/// 网关 `GET /v1/sessions` 允许的最大单页条数（1..=100）。
const SESSION_PAGE_LIMIT: u32 = 100;

/// 面向界面的客户端错误分类。
///
/// 只保留可本地化的类别，界面不直接展示可能包含服务端文本的 `ClientError` 明细。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFailure {
    /// 未登录、登录已失效或本地没有会话令牌。
    Unauthenticated,
    /// 当前运行环境没有可用的传输（例如缺失浏览器 fetch/ReadableStream 能力）。
    Unsupported,
    /// 其余传输、网关或响应解析错误。
    Other,
}

impl ChatFailure {
    /// 把客户端错误归类为界面可展示的错误类别。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }

    /// 该错误应展示的文案 key；`fallback` 用于登录/可用性之外的通用错误。
    pub fn message(self, fallback: Msg) -> Msg {
        match self {
            Self::Unauthenticated => Msg::ChatAuthRequired,
            Self::Unsupported => Msg::ChatUnavailable,
            Self::Other => fallback,
        }
    }
}

/// Chat 页会话数据的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ChatPhase {
    /// 未注入 client，保持原有静态占位。
    #[default]
    Static,
    /// 正在加载当前用户与会话列表。
    Loading,
    /// 当前用户与会话列表已就绪（列表可为空）。
    Ready,
    /// 加载失败，可重试。
    Failed(ChatFailure),
}

/// 新建会话后的操作错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatActionError {
    /// `create_session` 本身失败，没有创建会话。
    Create(ChatFailure),
    /// 会话已创建，但随后的列表刷新失败。
    Refresh(ChatFailure),
}

impl ChatActionError {
    /// 该操作错误对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Create(failure) => failure.message(Msg::ChatCreateFailed),
            Self::Refresh(failure) => failure.message(Msg::ChatLoadFailed),
        }
    }
}

/// 一次启动 hydration 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydrationOutcome {
    /// 当前用户与会话列表均加载成功。
    Ready {
        /// 当前用户。
        user: AuthUser,
        /// 会话列表（可为空）。
        sessions: Vec<SessionSummary>,
    },
    /// 当前用户或列表加载失败。
    Failed {
        /// 已解析出的当前用户（仅列表阶段失败时存在）。
        user: Option<AuthUser>,
        /// 错误分类。
        failure: ChatFailure,
    },
}

/// 一次新建会话（含随后列表刷新）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    /// `create_session` 失败，没有产生新会话。
    Failed(ChatFailure),
    /// 会话已创建；`refreshed` 为随后重新拉取的第一页列表或刷新失败原因。
    Created {
        /// 网关返回的新会话记录。
        summary: SessionSummary,
        /// 重新拉取的会话列表；失败时仍保留 `summary`。
        refreshed: Result<Vec<SessionSummary>, ChatFailure>,
    },
}

/// Chat 页的纯状态：当前用户、会话列表、选中项与新建/刷新进度。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatState {
    phase: ChatPhase,
    user: Option<AuthUser>,
    sessions: Vec<SessionSummary>,
    selected: Option<String>,
    creating: bool,
    action_error: Option<ChatActionError>,
}

impl ChatState {
    /// 未注入 client 时的静态状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入 client 后、首次渲染前的初始状态：等待 hydration。
    pub fn loading() -> Self {
        Self {
            phase: ChatPhase::Loading,
            ..Self::default()
        }
    }

    /// 当前加载阶段。
    pub fn phase(&self) -> &ChatPhase {
        &self.phase
    }

    /// 已加载的当前用户。
    pub fn user(&self) -> Option<&AuthUser> {
        self.user.as_ref()
    }

    /// 当前会话列表（保持服务端返回顺序）。
    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    /// 当前选中会话的 id。
    pub fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// 当前选中的会话；选中 id 不在列表中时为 `None`。
    pub fn selected_session(&self) -> Option<&SessionSummary> {
        let id = self.selected.as_deref()?;
        self.sessions.iter().find(|session| session.id == id)
    }

    /// 是否正在等待 `create_session`（含随后的列表刷新）。
    pub fn is_creating(&self) -> bool {
        self.creating
    }

    /// 最近一次新建/刷新操作留下的错误；重新开始 hydration 或再次新建时清除。
    pub fn action_error(&self) -> Option<ChatActionError> {
        self.action_error
    }

    /// 进入加载态并清除上一轮操作错误；在结果到达前保留已有数据。
    pub fn begin_hydration(&mut self) {
        self.phase = ChatPhase::Loading;
        self.action_error = None;
        self.creating = false;
    }

    /// 应用一次启动 hydration 的结果。
    ///
    /// 成功时保留仍然存在的选中项，否则选中第一条；失败时清空列表与选中项，但保留
    /// 列表阶段失败前已解析出的用户。
    pub fn apply_hydration(&mut self, outcome: HydrationOutcome) {
        self.creating = false;
        self.action_error = None;
        match outcome {
            HydrationOutcome::Ready { user, sessions } => {
                let previously_selected = self.selected.take();
                self.user = Some(user);
                self.sessions = sessions;
                self.phase = ChatPhase::Ready;
                self.selected = previously_selected
                    .filter(|id| self.sessions.iter().any(|session| &session.id == id))
                    .or_else(|| self.sessions.first().map(|session| session.id.clone()));
            }
            HydrationOutcome::Failed { user, failure } => {
                self.user = user;
                self.sessions.clear();
                self.selected = None;
                self.phase = ChatPhase::Failed(failure);
            }
        }
    }

    /// 开始新建会话；仅当列表已就绪且没有进行中的新建时返回 `true`。
    pub fn begin_create(&mut self) -> bool {
        if self.phase != ChatPhase::Ready || self.creating {
            return false;
        }
        self.creating = true;
        self.action_error = None;
        true
    }

    /// 应用一次新建会话的结果。
    ///
    /// 创建成功时选中新会话；刷新成功则以服务端列表为准（若列表缺少新会话则补到首位），
    /// 刷新失败时保留新会话并记录错误。
    pub fn apply_create(&mut self, outcome: CreateOutcome) {
        self.creating = false;
        match outcome {
            CreateOutcome::Failed(failure) => {
                self.action_error = Some(ChatActionError::Create(failure));
            }
            CreateOutcome::Created { summary, refreshed } => {
                self.selected = Some(summary.id.clone());
                match refreshed {
                    Ok(mut sessions) => {
                        if !sessions.iter().any(|session| session.id == summary.id) {
                            sessions.insert(0, summary);
                        }
                        self.sessions = sessions;
                        self.action_error = None;
                    }
                    Err(failure) => {
                        self.action_error = Some(ChatActionError::Refresh(failure));
                        match self
                            .sessions
                            .iter_mut()
                            .find(|session| session.id == summary.id)
                        {
                            Some(existing) => *existing = summary,
                            None => self.sessions.insert(0, summary),
                        }
                    }
                }
            }
        }
    }

    /// 选中列表中的会话；id 不存在时返回 `false` 并保持原选中项。
    pub fn select(&mut self, id: &str) -> bool {
        if self.sessions.iter().any(|session| session.id == id) {
            self.selected = Some(id.to_owned());
            true
        } else {
            false
        }
    }
}

/// 解析当前用户：已有令牌时校验当前会话，否则执行本地 owner bootstrap。
async fn resolve_user(client: &dyn ChironClient) -> Result<AuthUser, ChatFailure> {
    let result = if client.is_authenticated() {
        client.current_session().await
    } else {
        client.bootstrap_local().await
    };
    result.map_err(|error| ChatFailure::from_client_error(&error))
}

/// 执行启动 hydration：当前用户 → 第一页会话列表。
pub(crate) async fn hydrate(client: &dyn ChironClient) -> HydrationOutcome {
    let user = match resolve_user(client).await {
        Ok(user) => user,
        Err(failure) => {
            return HydrationOutcome::Failed {
                user: None,
                failure,
            };
        }
    };
    match client.list_sessions(SESSION_PAGE_LIMIT, 0).await {
        Ok(response) => HydrationOutcome::Ready {
            user,
            sessions: response.sessions,
        },
        Err(error) => HydrationOutcome::Failed {
            user: Some(user),
            failure: ChatFailure::from_client_error(&error),
        },
    }
}

/// 创建会话（空标题由网关填默认标题）并刷新第一页列表；刷新失败不回滚已创建的会话。
pub(crate) async fn create_session(client: &dyn ChironClient) -> CreateOutcome {
    let summary = match client
        .create_session(&CreateSessionRequest::default())
        .await
    {
        Ok(summary) => summary,
        Err(error) => return CreateOutcome::Failed(ChatFailure::from_client_error(&error)),
    };
    let refreshed = match client.list_sessions(SESSION_PAGE_LIMIT, 0).await {
        Ok(response) => Ok(response.sessions),
        Err(error) => Err(ChatFailure::from_client_error(&error)),
    };
    CreateOutcome::Created { summary, refreshed }
}

/// 当前用户的展示名：`name` → `nickname` → `username` → `email` → `id`，均为空时返回空串。
pub fn user_display_name(user: &AuthUser) -> String {
    [
        Some(user.name.as_str()),
        user.nickname.as_deref(),
        user.username.as_deref(),
        Some(user.email.as_str()),
        Some(user.id.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or_default()
    .to_owned()
}

/// 把 Unix 毫秒格式化为 UTC 的 `YYYY-MM-DD HH:MM UTC`；非正时间戳返回 `None`。
pub fn format_session_time(timestamp_ms: i64) -> Option<String> {
    if timestamp_ms <= 0 {
        return None;
    }
    let total_minutes = timestamp_ms / 60_000;
    let days = total_minutes.div_euclid(24 * 60);
    let minutes_of_day = total_minutes.rem_euclid(24 * 60);
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes_of_day / 60,
        minutes_of_day % 60
    ))
}

/// Unix 纪元天数 → 公历 (年, 月, 日)，算法见 Howard Hinnant 的 `civil_from_days`。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use async_trait::async_trait;
    use chiron_client::{EventStream, SessionListResponse};

    use super::*;

    fn owner() -> AuthUser {
        AuthUser {
            id: "user-1".to_owned(),
            email: "owner@local".to_owned(),
            name: "Owner".to_owned(),
            role: "owner".to_owned(),
            ..AuthUser::default()
        }
    }

    fn session(id: &str, title: &str, updated_at: i64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            model: None,
            created_at: updated_at,
            updated_at,
        }
    }

    fn http_error() -> ClientError {
        ClientError::HttpStatus {
            status: 500,
            code: None,
            message: None,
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

    struct FakeState {
        authenticated: bool,
        bootstrap_result: Result<AuthUser, ClientError>,
        current_session_result: Result<AuthUser, ClientError>,
        sessions_result: Result<Vec<SessionSummary>, ClientError>,
        create_result: Result<SessionSummary, ClientError>,
        bootstrap_calls: u32,
        current_session_calls: u32,
        list_calls: u32,
        create_calls: u32,
    }

    impl Default for FakeState {
        fn default() -> Self {
            Self {
                authenticated: false,
                bootstrap_result: Ok(owner()),
                current_session_result: Ok(owner()),
                sessions_result: Ok(vec![session("sess_1", "First chat", 1_700_000_000_000)]),
                create_result: Ok(session("sess_new", "New chat", 1_700_000_100_000)),
                bootstrap_calls: 0,
                current_session_calls: 0,
                list_calls: 0,
                create_calls: 0,
            }
        }
    }

    #[derive(Clone, Default)]
    struct FakeClient {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeClient {
        fn new(configure: impl FnOnce(&mut FakeState)) -> Self {
            let client = Self::default();
            client.write(configure);
            client
        }

        fn read<R>(&self, f: impl FnOnce(&FakeState) -> R) -> R {
            f(&self.state.lock().expect("fake client state poisoned"))
        }

        fn write<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
            f(&mut self.state.lock().expect("fake client state poisoned"))
        }
    }

    fn fake_unsupported() -> ClientError {
        ClientError::Unsupported("not implemented by the test fake".to_owned())
    }

    #[async_trait]
    impl ChironClient for FakeClient {
        async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
            self.write(|state| {
                state.bootstrap_calls += 1;
                if state.bootstrap_result.is_ok() {
                    state.authenticated = true;
                }
                state.bootstrap_result.clone()
            })
        }

        async fn login(&self, _identifier: &str, _password: &str) -> Result<AuthUser, ClientError> {
            Err(fake_unsupported())
        }

        async fn current_session(&self) -> Result<AuthUser, ClientError> {
            self.write(|state| {
                state.current_session_calls += 1;
                state.current_session_result.clone()
            })
        }

        async fn logout(&self) -> Result<(), ClientError> {
            self.write(|state| {
                state.authenticated = false;
            });
            Ok(())
        }

        async fn list_sessions(
            &self,
            _limit: u32,
            _offset: u32,
        ) -> Result<SessionListResponse, ClientError> {
            self.write(|state| {
                state.list_calls += 1;
                state.sessions_result.clone()
            })
            .map(SessionListResponse::new)
        }

        async fn create_session(
            &self,
            _request: &CreateSessionRequest,
        ) -> Result<SessionSummary, ClientError> {
            self.write(|state| {
                state.create_calls += 1;
                state.create_result.clone()
            })
        }

        async fn get_session(&self, _id: &str) -> Result<SessionSummary, ClientError> {
            Err(fake_unsupported())
        }

        async fn delete_session(&self, _id: &str) -> Result<(), ClientError> {
            Err(fake_unsupported())
        }

        async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
            Err(fake_unsupported())
        }

        fn is_authenticated(&self) -> bool {
            self.read(|state| state.authenticated)
        }
    }

    fn ready_state() -> ChatState {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![
                session("sess_1", "First chat", 1_700_000_000_000),
                session("sess_2", "Second chat", 1_700_000_200_000),
            ],
        });
        state
    }

    #[test]
    fn static_state_rejects_session_actions_until_ready() {
        let mut state = ChatState::new();
        assert_eq!(state.phase(), &ChatPhase::Static);
        assert!(state.user().is_none());
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert!(!state.is_creating());
        assert_eq!(state.action_error(), None);
        assert!(!state.begin_create());
        assert!(!state.select("sess_1"));
    }

    #[test]
    fn hydration_success_populates_user_sessions_and_selects_first() {
        let mut state = ChatState::loading();
        assert_eq!(state.phase(), &ChatPhase::Loading);

        let first = session("sess_1", "First chat", 1_700_000_000_000);
        let second = session("sess_2", "Second chat", 1_700_000_200_000);
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![first.clone(), second.clone()],
        });

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert_eq!(state.sessions(), &[first.clone(), second]);
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(state.selected_session(), Some(&first));
        assert_eq!(state.action_error(), None);
        assert!(!state.is_creating());
    }

    #[test]
    fn empty_hydration_is_ready_without_selection() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: Vec::new(),
        });

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert_eq!(state.selected_session(), None);
        // 空列表仍可直接新建会话。
        assert!(state.begin_create());
    }

    #[test]
    fn auth_failure_clears_data_and_hydration_can_be_retried() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Failed {
            user: None,
            failure: ChatFailure::Unauthenticated,
        });

        assert_eq!(
            state.phase(),
            &ChatPhase::Failed(ChatFailure::Unauthenticated)
        );
        assert!(state.user().is_none());
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert!(!state.begin_create());

        state.begin_hydration();
        assert_eq!(state.phase(), &ChatPhase::Loading);
        assert_eq!(state.action_error(), None);

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_1"));
    }

    #[test]
    fn list_failure_keeps_the_resolved_user() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        state.apply_hydration(HydrationOutcome::Failed {
            user: Some(owner()),
            failure: ChatFailure::Other,
        });

        assert_eq!(state.phase(), &ChatPhase::Failed(ChatFailure::Other));
        assert_eq!(state.user(), Some(&owner()));
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
    }

    #[test]
    fn selecting_an_existing_session_updates_selection_and_unknown_ids_are_ignored() {
        let mut state = ready_state();
        assert_eq!(state.selected_id(), Some("sess_1"));

        assert!(state.select("sess_2"));
        assert_eq!(state.selected_id(), Some("sess_2"));
        assert_eq!(
            state.selected_session().map(|session| session.id.as_str()),
            Some("sess_2")
        );

        assert!(!state.select("missing"));
        assert_eq!(state.selected_id(), Some("sess_2"));
    }

    #[test]
    fn rehydration_keeps_selection_when_the_session_still_exists() {
        let mut state = ready_state();
        assert!(state.select("sess_2"));

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![
                session("sess_3", "Third chat", 1_700_000_300_000),
                session("sess_2", "Second chat", 1_700_000_200_000),
            ],
        });
        assert_eq!(state.selected_id(), Some("sess_2"));

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_3", "Third chat", 1_700_000_300_000)],
        });
        assert_eq!(state.selected_id(), Some("sess_3"));
    }

    #[test]
    fn begin_create_only_runs_when_ready_and_not_already_creating() {
        let mut state = ChatState::new();
        assert!(!state.begin_create());

        let mut state = ready_state();
        assert!(state.begin_create());
        assert!(state.is_creating());
        assert!(!state.begin_create());
    }

    #[test]
    fn create_success_refreshes_list_and_selects_created_session() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Ok(vec![
                created.clone(),
                session("sess_2", "Second chat", 1_700_000_200_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]),
        });

        assert!(!state.is_creating());
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.selected_session(), Some(&created));
        assert_eq!(state.sessions().len(), 3);
        assert_eq!(state.sessions()[0], created);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn create_success_prepends_the_summary_when_the_refresh_omits_it() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Ok(vec![session("sess_1", "First chat", 1_700_000_000_000)]),
        });

        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.sessions()[0], created);
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn refresh_failure_keeps_the_created_session_and_sets_a_load_error() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Err(ChatFailure::Other),
        });

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.selected_session(), Some(&created));
        assert_eq!(state.sessions()[0], created);
        assert_eq!(
            state.action_error(),
            Some(ChatActionError::Refresh(ChatFailure::Other))
        );
        assert_eq!(
            state.action_error().map(ChatActionError::message),
            Some(Msg::ChatLoadFailed)
        );
    }

    #[test]
    fn create_failure_sets_the_create_error_and_keeps_the_selection() {
        let mut state = ready_state();
        assert!(state.begin_create());

        state.apply_create(CreateOutcome::Failed(ChatFailure::Unsupported));

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(
            state.action_error(),
            Some(ChatActionError::Create(ChatFailure::Unsupported))
        );
        assert_eq!(
            state.action_error().map(ChatActionError::message),
            Some(Msg::ChatUnavailable)
        );
    }

    #[test]
    fn failure_categories_map_to_localized_message_keys() {
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::Unauthenticated("missing".to_owned())),
            ChatFailure::Unauthenticated
        );
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::Unsupported("none".to_owned())),
            ChatFailure::Unsupported
        );
        assert_eq!(
            ChatFailure::from_client_error(&http_error()),
            ChatFailure::Other
        );
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::InvalidResponse("bad".to_owned())),
            ChatFailure::Other
        );

        assert_eq!(
            ChatFailure::Unauthenticated.message(Msg::ChatLoadFailed),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            ChatFailure::Unsupported.message(Msg::ChatCreateFailed),
            Msg::ChatUnavailable
        );
        assert_eq!(
            ChatFailure::Other.message(Msg::ChatLoadFailed),
            Msg::ChatLoadFailed
        );
        assert_eq!(
            ChatActionError::Create(ChatFailure::Unauthenticated).message(),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            ChatActionError::Create(ChatFailure::Other).message(),
            Msg::ChatCreateFailed
        );
        assert_eq!(
            ChatActionError::Refresh(ChatFailure::Other).message(),
            Msg::ChatLoadFailed
        );
    }

    #[test]
    fn user_display_name_prefers_name_then_other_identifiers() {
        let with_id = AuthUser {
            id: "u1".to_owned(),
            ..AuthUser::default()
        };
        assert_eq!(user_display_name(&with_id), "u1");

        let with_email = AuthUser {
            email: "owner@local".to_owned(),
            ..with_id.clone()
        };
        assert_eq!(user_display_name(&with_email), "owner@local");

        let with_username = AuthUser {
            username: Some("owner".to_owned()),
            ..with_email.clone()
        };
        assert_eq!(user_display_name(&with_username), "owner");

        let with_nickname = AuthUser {
            nickname: Some("Boss".to_owned()),
            ..with_username.clone()
        };
        assert_eq!(user_display_name(&with_nickname), "Boss");

        let with_name = AuthUser {
            name: "  Owner  ".to_owned(),
            ..with_nickname
        };
        assert_eq!(user_display_name(&with_name), "Owner");
        assert_eq!(user_display_name(&AuthUser::default()), "");
    }

    #[test]
    fn session_time_formats_utc_and_rejects_missing_timestamps() {
        assert_eq!(format_session_time(0), None);
        assert_eq!(format_session_time(-1), None);
        assert_eq!(
            format_session_time(1_700_000_000_000).as_deref(),
            Some("2023-11-14 22:13 UTC")
        );
        assert_eq!(
            format_session_time(1_704_067_200_000).as_deref(),
            Some("2024-01-01 00:00 UTC")
        );
        assert_eq!(
            format_session_time(1_709_251_199_000).as_deref(),
            Some("2024-02-29 23:59 UTC")
        );
    }

    #[test]
    fn hydrate_future_bootstraps_signed_out_user_and_lists_sessions() {
        let fake = FakeClient::default();
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Ready {
                user: owner(),
                sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
            }
        );
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 1);
            assert_eq!(state.current_session_calls, 0);
            assert_eq!(state.list_calls, 1);
            assert!(state.authenticated);
        });
    }

    #[test]
    fn hydrate_future_reuses_the_current_session_when_authenticated() {
        let fake = FakeClient::new(|state| state.authenticated = true);
        let outcome = block_on(hydrate(&fake));

        assert!(matches!(outcome, HydrationOutcome::Ready { .. }));
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 0);
            assert_eq!(state.current_session_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn hydrate_future_maps_an_auth_failure_without_listing_sessions() {
        let fake = FakeClient::new(|state| {
            state.bootstrap_result = Err(ClientError::Unauthenticated("missing".to_owned()));
        });
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Failed {
                user: None,
                failure: ChatFailure::Unauthenticated,
            }
        );
        fake.read(|state| assert_eq!(state.list_calls, 0));
    }

    #[test]
    fn hydrate_future_maps_a_list_failure_but_keeps_the_user() {
        let fake = FakeClient::new(|state| state.sessions_result = Err(http_error()));
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Failed {
                user: Some(owner()),
                failure: ChatFailure::Other,
            }
        );
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_creates_with_an_empty_title_and_refreshes_the_list() {
        let fake = FakeClient::new(|state| {
            state.sessions_result = Ok(vec![
                session("sess_new", "New chat", 1_700_000_100_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]);
        });
        let outcome = block_on(create_session(&fake));

        assert_eq!(
            outcome,
            CreateOutcome::Created {
                summary: session("sess_new", "New chat", 1_700_000_100_000),
                refreshed: Ok(vec![
                    session("sess_new", "New chat", 1_700_000_100_000),
                    session("sess_1", "First chat", 1_700_000_000_000),
                ]),
            }
        );
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_keeps_the_created_summary_when_refreshing_fails() {
        let fake = FakeClient::new(|state| state.sessions_result = Err(http_error()));
        let outcome = block_on(create_session(&fake));

        assert_eq!(
            outcome,
            CreateOutcome::Created {
                summary: session("sess_new", "New chat", 1_700_000_100_000),
                refreshed: Err(ChatFailure::Other),
            }
        );
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_maps_a_create_failure_without_refreshing() {
        let fake = FakeClient::new(|state| {
            state.create_result = Err(ClientError::Unsupported("none".to_owned()));
        });
        let outcome = block_on(create_session(&fake));

        assert_eq!(outcome, CreateOutcome::Failed(ChatFailure::Unsupported));
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 0);
        });
    }

    #[test]
    fn failed_hydration_can_be_retried_through_the_fake_client() {
        let fake = FakeClient::new(|state| {
            state.bootstrap_result = Err(ClientError::Unauthenticated("missing".to_owned()));
        });
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));
        assert_eq!(
            state.phase(),
            &ChatPhase::Failed(ChatFailure::Unauthenticated)
        );
        assert!(state.sessions().is_empty());

        fake.write(|state| state.bootstrap_result = Ok(owner()));
        state.begin_hydration();
        state.apply_hydration(block_on(hydrate(&fake)));

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert_eq!(state.selected_id(), Some("sess_1"));
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 2);
            // 第一次 hydration 在用户阶段就失败，没有请求会话列表。
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn fake_client_futures_drive_chat_state_through_create() {
        let fake = FakeClient::default();
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_1"));

        fake.write(|state| {
            state.sessions_result = Ok(vec![
                session("sess_new", "New chat", 1_700_000_100_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]);
        });
        assert!(state.begin_create());
        assert!(state.is_creating());
        state.apply_create(block_on(create_session(&fake)));

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn with_client_constructs_a_loading_shell_while_new_stays_static() {
        use crate::i18n::Lang;
        use crate::shell::AppShell;
        use crate::theme::ThemeName;

        let static_shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(static_shell.chat_state().phase(), &ChatPhase::Static);
        assert!(static_shell.chat_state().sessions().is_empty());
        assert!(static_shell.chat_state().user().is_none());

        let shell = AppShell::with_client(
            ThemeName::ChironDark,
            Lang::Ar,
            Arc::new(FakeClient::default()),
        );
        assert_eq!(shell.chat_state().phase(), &ChatPhase::Loading);
        assert!(shell.chat_state().sessions().is_empty());
        assert!(!shell.chat_state().is_creating());
    }
}
