//! Billing / Usage 页面：真实 token 用量。
//!
//! 本页只展示 `ChironClient::get_usage(&UsageQuery)`（`GET /v1/usage`）返回的**真实**数据：
//! 总量、按 UTC 日、按回合状态、按模型的 token 分桶。没有价格表、币种、预算、订阅或付款
//! 数据，因此本页不显示金额/费用，也不会估算缺失的 token。页面内没有硬编码的 HTTP 地址或
//! token；真实加载只通过注入的 [`ChironClient`] 适配器 [`ClientUsageSource`] 发出。
//!
//! # 集成（Shell owner）
//!
//! ```ignore
//! use chiron_ui::pages::billing::BillingPage;
//!
//! // 创建一次实体；页面在首次 render 时自动发起初始加载（也可显式调用 ensure_loaded）。
//! let page = cx.new(|_| BillingPage::with_client(client.clone(), dsh_theme, lang));
//!
//! // 主题/语言切换时同步（随后由外层 notify）：
//! page.update(cx, |page, cx| {
//!     page.set_theme(dsh_theme);
//!     page.set_lang(lang);
//!     cx.notify();
//! });
//!
//! // 渲染：把 Entity<BillingPage> 作为子元素放进页面内容区即可。
//! div().child(page.clone())
//! ```
//!
//! 页面是独立的 GPUI 实体，不读取 `AppShell` 的私有字段，也不依赖窗口尺寸。
//!
//! # wasm 与时钟
//!
//! “近 7 天 / 近 30 天”需要一个“当前时间”。裸 `wasm32-unknown-unknown` 的
//! `std::time::SystemTime::now()` 会直接 trap，因此默认 [`SystemUsageClock`] 在 wasm 上返回
//! `None`；此时相对区间会在页面内显示真实错误（不发送请求），而“全部”和“自定义 Unix ms”
//! 仍然可用。Web 宿主若能从 `Date.now()` 读取墙钟，可用
//! [`BillingPage::with_client_and_clock`] 注入自己的 [`UsageClock`]。
//!
//! ```ignore
//! // 在 chiron-web 等已有 js_sys 依赖的宿主 crate 中：
//! use chiron_ui::pages::billing::{BillingPage, UsageClock};
//!
//! struct WebClock;
//! impl UsageClock for WebClock {
//!     fn now_ms(&self) -> Option<i64> {
//!         Some(js_sys::Date::now() as i64)
//!     }
//! }
//!
//! let page = cx.new(|_| {
//!     BillingPage::with_client_and_clock(client.clone(), theme, lang, Arc::new(WebClock))
//! });
//! ```
//!
//! # 数据语义
//!
//! 时间区间是 Unix 毫秒、左闭右开 `[from, to)`；默认 `from = None, to = None`（全部）。
//! 服务端回显的 `from` / `to` 会原样显示在“统计区间”中；`total.turns == 0` 时显示真实空态，
//! 不显示示例数字。失败（401/403/500/网络/响应无法解析/客户端不支持）不会伪装成 0 用量，
//! 而是展示错误与重试。

use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, TransportErrorKind, UsageDay, UsageModelBucket, UsageQuery,
    UsageStatusBucket, UsageSummary, UsageTotals,
};
use futures_util::future::LocalBoxFuture;
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Badge, BadgeTone, Button, ButtonSize, InputField, Pill, apply_type, color,
};
use crate::dsh_theme::{DshPalette, DshTheme};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_4,
    DSH_SPACE_6, DSH_SPACE_8, DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_SPACE_32,
    DSH_TYPE_BODY, DSH_TYPE_COMPACT_STRONG, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_H1, DSH_TYPE_SMALL,
    DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L, DSH_TYPE_TITLE_M,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};

/// 页面内容列最大宽度（与 DSH 页面容器 + Home 使用的 960 列一致）。
const BILLING_CONTENT_WIDTH: f32 = 960.0;
/// 一天的毫秒数。
pub const USAGE_DAY_MS: i64 = 86_400_000;
/// “近 7 天”的毫秒跨度。
pub const USAGE_WEEK_MS: i64 = 7 * USAGE_DAY_MS;
/// “近 30 天”的毫秒跨度。
pub const USAGE_MONTH_MS: i64 = 30 * USAGE_DAY_MS;

// ---------------------------------------------------------------------------
// 时间与数据源抽象
// ---------------------------------------------------------------------------

/// 墙钟抽象：把相对区间（近 7 天 / 近 30 天）换算为 Unix 毫秒。
///
/// `None` 表示当前环境无法读取墙钟（例如未注入时钟的裸 wasm）。页面不会用 0 或其他假时间
/// 代替：相对区间会显示真实错误，`All` 与自定义 Unix ms 区间不需要时钟。
pub trait UsageClock: 'static {
    /// 当前 Unix 毫秒；无法读取时返回 `None`。
    fn now_ms(&self) -> Option<i64>;
}

/// 默认时钟：桌面/原生读取系统时间；wasm32 返回 `None`（std 的 `SystemTime::now` 在
/// `wasm32-unknown-unknown` 上会 trap），由宿主注入 [`UsageClock`] 后启用相对区间。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemUsageClock;

impl UsageClock for SystemUsageClock {
    #[cfg(not(target_arch = "wasm32"))]
    fn now_ms(&self) -> Option<i64> {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        i64::try_from(elapsed.as_millis()).ok()
    }

    #[cfg(target_arch = "wasm32")]
    fn now_ms(&self) -> Option<i64> {
        None
    }
}

/// Billing 页面的数据源抽象。真实实现是 [`ClientUsageSource`]；测试可注入最小 fake。
///
/// future 使用 [`LocalBoxFuture`]：wasm 上 `ChironClient` 的 `get_usage` future 是 `?Send`
/// （`async_trait(?Send)`），GPUI 的 `cx.spawn` 也不要求 `Send`，因此两端共用同一种 future。
pub trait UsageDataSource: 'static {
    /// 读取某个 `[from, to)` 区间的真实 token 用量。
    fn fetch_usage(
        &self,
        query: UsageQuery,
    ) -> LocalBoxFuture<'static, Result<UsageSummary, ClientError>>;
}

/// 真实适配器：把 [`UsageDataSource`] 接到 `ChironClient::get_usage`。
///
/// 不读取环境变量、不拼 HTTP 地址、不接触 token；所有传输/鉴权由注入的 client 完成。
pub struct ClientUsageSource {
    client: Arc<dyn ChironClient>,
}

impl ClientUsageSource {
    /// 包装真实 client。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl UsageDataSource for ClientUsageSource {
    fn fetch_usage(
        &self,
        query: UsageQuery,
    ) -> LocalBoxFuture<'static, Result<UsageSummary, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.get_usage(&query).await })
    }
}

// ---------------------------------------------------------------------------
// 纯状态控制器
// ---------------------------------------------------------------------------

/// 页面当前选中的时间范围选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageRange {
    /// 不设上下界（`UsageQuery::default()`）。
    All,
    /// `[now - 7d, now)`。
    Last7Days,
    /// `[now - 30d, now)`。
    Last30Days,
    /// 由两个 Unix ms 输入框决定；应用时才发送请求。
    Custom,
}

impl UsageRange {
    /// 全部选项（与筛选条的展示顺序一致）。
    pub const ALL: [UsageRange; 4] = [Self::All, Self::Last7Days, Self::Last30Days, Self::Custom];

    /// 稳定的选项 id 后缀（用于元素 id / accessibility id）。
    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Last7Days => "7d",
            Self::Last30Days => "30d",
            Self::Custom => "custom",
        }
    }
}

/// 自定义区间输入校验失败的原因（本地拦截，不发送无效请求）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomRangeError {
    /// 起始值不是整数。
    FromInvalid,
    /// 结束值不是整数。
    ToInvalid,
    /// 起始值为负数。
    NegativeFrom,
    /// 结束值为负数。
    NegativeTo,
    /// 起始值大于结束值。
    FromAfterTo,
}

/// 筛选区需要展示的问题。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeProblem {
    /// 自定义区间输入无效。
    Invalid(CustomRangeError),
    /// 宿主没有可用的墙钟，无法计算相对区间。
    ClockUnavailable,
}

/// 一次已发出的加载请求（世代号 + 实际发送的查询）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageRequest {
    generation: u64,
    query: UsageQuery,
}

impl UsageRequest {
    /// 请求的世代号；每次新请求递增，旧世代结果会被忽略。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 实际发送给 `get_usage` 的查询。
    pub fn query(&self) -> UsageQuery {
        self.query
    }
}

/// 加载失败的真实原因。视图层按语言渲染标题/说明，原始详情只做展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageFailure {
    /// 未登录或登录失效（401 / `ClientError::Unauthenticated`）。
    Unauthenticated(String),
    /// 服务端返回非 2xx 状态（401 已归入 [`UsageFailure::Unauthenticated`]）。
    Http {
        /// HTTP 状态码。
        status: u16,
        /// 服务端错误码（若返回）。
        code: Option<String>,
        /// 已由 client 脱敏/截断的错误消息。
        message: Option<String>,
    },
    /// 传输失败（超时/连接/请求/响应体读取）。
    Network {
        /// 细分类别。
        kind: Option<TransportErrorKind>,
        /// 传输层消息（transport 客户端已脱敏）。
        message: String,
    },
    /// 响应不符合 DTO 契约。
    InvalidResponse(String),
    /// 客户端实现不支持用量查询（trait 默认实现）。
    Unsupported(String),
    /// 客户端配置错误。
    Config(String),
    /// 响应超过大小限制。
    ResponseTooLarge {
        /// 限制字节数。
        limit: usize,
    },
}

impl UsageFailure {
    fn from_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(message) => Self::Unauthenticated(message.clone()),
            ClientError::HttpStatus {
                status: 401,
                message,
                ..
            } => Self::Unauthenticated(message.clone().unwrap_or_default()),
            ClientError::HttpStatus {
                status,
                code,
                message,
            } => Self::Http {
                status: *status,
                code: code.clone(),
                message: message.clone(),
            },
            ClientError::Transport { kind, message } => Self::Network {
                kind: Some(*kind),
                message: message.clone(),
            },
            ClientError::InvalidResponse(message) => Self::InvalidResponse(message.clone()),
            ClientError::Unsupported(message) => Self::Unsupported(message.clone()),
            ClientError::Config(message) => Self::Config(message.clone()),
            ClientError::ResponseTooLarge { limit } => Self::ResponseTooLarge { limit: *limit },
        }
    }
}

/// 页面加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsagePhase {
    /// 尚未发起初始加载。
    Idle,
    /// 请求进行中；不显示旧数据，避免把上一区间的数字当成当前结果。
    Loading,
    /// 成功；空结果也在这里，用 `total.turns == 0` 判断空态。
    Ready(UsageSummary),
    /// 失败；不提供任何假 0。
    Failed(UsageFailure),
}

impl UsagePhase {
    /// 当前是否正在加载。
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    /// 成功时为服务端返回的汇总。
    pub fn summary(&self) -> Option<&UsageSummary> {
        match self {
            Self::Ready(summary) => Some(summary),
            _ => None,
        }
    }

    /// 失败时的真实原因。
    pub fn failure(&self) -> Option<&UsageFailure> {
        match self {
            Self::Failed(failure) => Some(failure),
            _ => None,
        }
    }

    /// 是否成功且区间内没有任何回合（真实空态，不是失败）。
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Ready(summary) if summary.total.turns == 0)
    }
}

/// 纯状态控制器：不依赖 GPUI 窗口，可在无窗口测试中直接驱动。
///
/// 防重复：相同查询在飞行中不会被再次发出；刚成功加载过的相同查询在再次点击筛选时不会重发
/// （显式“刷新/重试”会强制重发，但同样不会在飞行中重复）。所有结果都带世代号，范围切换后
/// 旧请求的迟到结果会被忽略。
#[derive(Debug, Clone)]
pub struct UsageController {
    selected: UsageRange,
    custom_from: String,
    custom_to: String,
    range_problem: Option<RangeProblem>,
    phase: UsagePhase,
    generation: u64,
    in_flight: Option<UsageRequest>,
    last_success: Option<UsageQuery>,
}

impl Default for UsageController {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageController {
    /// 初始状态：选中“全部”，尚未加载。
    pub fn new() -> Self {
        Self {
            selected: UsageRange::All,
            custom_from: String::new(),
            custom_to: String::new(),
            range_problem: None,
            phase: UsagePhase::Idle,
            generation: 0,
            in_flight: None,
            last_success: None,
        }
    }

    /// 当前加载阶段。
    pub fn phase(&self) -> &UsagePhase {
        &self.phase
    }

    /// 当前选中的时间范围选项。
    pub fn selected_range(&self) -> UsageRange {
        self.selected
    }

    /// 自定义区间起始输入（Unix ms 文本）。
    pub fn custom_from(&self) -> &str {
        &self.custom_from
    }

    /// 自定义区间结束输入（Unix ms 文本）。
    pub fn custom_to(&self) -> &str {
        &self.custom_to
    }

    /// 筛选区当前的问题（输入无效 / 时钟不可用）。
    pub fn range_problem(&self) -> Option<RangeProblem> {
        self.range_problem
    }

    /// 是否有请求在飞行中。
    pub fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// 更新自定义起始输入；同时清除上一轮筛选错误。
    pub fn set_custom_from(&mut self, text: impl Into<String>) {
        self.custom_from = text.into();
        self.range_problem = None;
    }

    /// 更新自定义结束输入；同时清除上一轮筛选错误。
    pub fn set_custom_to(&mut self, text: impl Into<String>) {
        self.custom_to = text.into();
        self.range_problem = None;
    }

    /// 首次加载：仅在 `Idle` 时发出当前选项的请求。
    ///
    /// 默认选项是“全部”，不需要时钟；`now_ms` 只有在先前已切到相对区间时才需要。
    pub fn initial_request(&mut self, now_ms: Option<i64>) -> Option<UsageRequest> {
        if !matches!(self.phase, UsagePhase::Idle) || self.in_flight.is_some() {
            return None;
        }
        match self.resolve_query(now_ms) {
            Ok(query) => self.start(query, true),
            Err(problem) => {
                self.range_problem = Some(problem);
                None
            }
        }
    }

    /// 选择一个时间范围。
    ///
    /// - `All` / `Last7Days` / `Last30Days`：立即按真实 `UsageQuery` 发起请求；
    /// - `Custom`：只切换表单，不发送；等待 [`Self::apply_custom`]；
    /// - 与在飞查询或刚成功查询完全相同的请求会被去重（返回 `None`）。
    pub fn select_range(&mut self, range: UsageRange, now_ms: Option<i64>) -> Option<UsageRequest> {
        self.selected = range;
        self.range_problem = None;
        if range == UsageRange::Custom {
            return None;
        }
        match self.resolve_query(now_ms) {
            Ok(query) => self.start(query, false),
            Err(problem) => {
                self.range_problem = Some(problem);
                None
            }
        }
    }

    /// 应用自定义区间：解析 Unix ms 文本并发送真实请求。
    ///
    /// 留空表示该侧不设限；`from == to` 是合法空区间（服务端返回零总量/空数组），照常发送。
    /// 非整数、负数或 `from > to` 在本地拦截并给出错误，不发送无效请求。
    pub fn apply_custom(&mut self) -> Option<UsageRequest> {
        self.selected = UsageRange::Custom;
        match self.parse_custom() {
            Ok(query) => self.start(query, false),
            Err(error) => {
                self.range_problem = Some(RangeProblem::Invalid(error));
                None
            }
        }
    }

    /// 失败后的重试：重新按当前选项计算查询并强制重发（在飞时仍去重）。
    pub fn retry(&mut self, now_ms: Option<i64>) -> Option<UsageRequest> {
        self.refresh(now_ms)
    }

    /// 显式刷新：与 [`Self::retry`] 相同，允许重发刚成功过的相同查询。
    pub fn refresh(&mut self, now_ms: Option<i64>) -> Option<UsageRequest> {
        match self.resolve_query(now_ms) {
            Ok(query) => self.start(query, true),
            Err(problem) => {
                self.range_problem = Some(problem);
                None
            }
        }
    }

    /// 把数据源返回的结果应用到控制器；只有当前请求世代的结果会被接受。
    ///
    /// 返回 `true` 表示结果已应用（成功或失败），`false` 表示过期或重复的结果被忽略。
    pub fn apply_result(
        &mut self,
        request: &UsageRequest,
        result: Result<UsageSummary, ClientError>,
    ) -> bool {
        if self.in_flight != Some(*request) || self.generation != request.generation {
            return false;
        }
        self.in_flight = None;
        match result {
            Ok(summary) => {
                self.last_success = Some(request.query);
                self.phase = UsagePhase::Ready(summary);
            }
            Err(error) => {
                self.last_success = None;
                self.phase = UsagePhase::Failed(UsageFailure::from_error(&error));
            }
        }
        true
    }

    /// 无窗口的便捷加载：向数据源发一次真实请求并把结果应用到当前世代。
    pub async fn load(&mut self, source: &dyn UsageDataSource, request: &UsageRequest) -> bool {
        let result = source.fetch_usage(request.query()).await;
        self.apply_result(request, result)
    }

    fn resolve_query(&self, now_ms: Option<i64>) -> Result<UsageQuery, RangeProblem> {
        match self.selected {
            UsageRange::All => Ok(UsageQuery::new()),
            UsageRange::Last7Days => {
                let now = now_ms.ok_or(RangeProblem::ClockUnavailable)?;
                Ok(UsageQuery::new()
                    .from_ms(now.saturating_sub(USAGE_WEEK_MS))
                    .to_ms(now))
            }
            UsageRange::Last30Days => {
                let now = now_ms.ok_or(RangeProblem::ClockUnavailable)?;
                Ok(UsageQuery::new()
                    .from_ms(now.saturating_sub(USAGE_MONTH_MS))
                    .to_ms(now))
            }
            UsageRange::Custom => self.parse_custom().map_err(RangeProblem::Invalid),
        }
    }

    fn parse_custom(&self) -> Result<UsageQuery, CustomRangeError> {
        let from = parse_bound(&self.custom_from, true)?;
        let to = parse_bound(&self.custom_to, false)?;
        if let (Some(from), Some(to)) = (from, to)
            && from > to
        {
            return Err(CustomRangeError::FromAfterTo);
        }
        Ok(UsageQuery { from, to })
    }

    fn start(&mut self, query: UsageQuery, force: bool) -> Option<UsageRequest> {
        if self.in_flight.is_some_and(|request| request.query == query) {
            return None;
        }
        if !force && matches!(self.phase, UsagePhase::Ready(_)) && self.last_success == Some(query)
        {
            return None;
        }
        self.range_problem = None;
        self.generation = self.generation.wrapping_add(1);
        let request = UsageRequest {
            generation: self.generation,
            query,
        };
        self.in_flight = Some(request);
        self.phase = UsagePhase::Loading;
        Some(request)
    }
}

fn parse_bound(text: &str, from: bool) -> Result<Option<i64>, CustomRangeError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<i64>() {
        Ok(value) if value < 0 => Err(if from {
            CustomRangeError::NegativeFrom
        } else {
            CustomRangeError::NegativeTo
        }),
        Ok(value) => Ok(Some(value)),
        Err(_) => Err(if from {
            CustomRangeError::FromInvalid
        } else {
            CustomRangeError::ToInvalid
        }),
    }
}

// ---------------------------------------------------------------------------
// 纯格式化辅助
// ---------------------------------------------------------------------------

/// 千分位分组（ASCII 数字与逗号），用于精确展示 u64 级 token 数，避免缩写丢精度。
pub fn format_count(value: u128) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

/// 输入 + 输出 token 之和，使用 `u128` 防止溢出。
pub fn sum_tokens(input: u64, output: u64) -> u128 {
    u128::from(input) + u128::from(output)
}

/// 把 Unix 毫秒格式化为 `YYYY-MM-DD HH:MM:SS UTC`。
pub fn format_utc_datetime(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

/// Howard Hinnant 的 `civil_from_days`：Unix 天数 → 公历 (year, month, day)。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_unix_bound(value: Option<i64>, lang: Lang) -> String {
    match value {
        Some(ms) if ms >= 0 => format_count(ms as u128),
        Some(ms) => ms.to_string(),
        None => t(lang, BillingCopy::UnboundedValue).to_owned(),
    }
}

/// 服务端回显区间的两行文案：`(人类可读 UTC 区间, 精确 Unix ms 行)`。
fn range_echo_texts(lang: Lang, from: Option<i64>, to: Option<i64>) -> (String, String) {
    let human = match (from, to) {
        (None, None) => t(lang, BillingCopy::RangeAll).to_owned(),
        _ => {
            let lower = match from {
                Some(ms) => format_utc_datetime(ms),
                None => t(lang, BillingCopy::RangeUnboundedLower).to_owned(),
            };
            let upper = match to {
                Some(ms) => format_utc_datetime(ms),
                None => t(lang, BillingCopy::RangeUnboundedUpper).to_owned(),
            };
            format!("{lower} → {upper}")
        }
    };
    let from_text = format_unix_bound(from, lang);
    let to_text = format_unix_bound(to, lang);
    let exact = fill(
        t(lang, BillingCopy::RangeExact),
        &[("from", &from_text), ("to", &to_text)],
    );
    (human, exact)
}

fn status_text(lang: Lang, status: &str) -> String {
    let key = match status {
        "running" => BillingCopy::StatusRunning,
        "completed" => BillingCopy::StatusCompleted,
        "failed" => BillingCopy::StatusFailed,
        "cancelled" => BillingCopy::StatusCancelled,
        _ => return status.to_owned(),
    };
    t(lang, key).to_owned()
}

fn status_dot_color(palette: DshPalette, status: &str) -> &'static str {
    match status {
        "running" => palette.state.business_primary,
        "completed" => palette.state.success_primary,
        "failed" => palette.state.error_primary,
        "cancelled" => palette.state.warn_primary,
        _ => palette.label.tertiary,
    }
}

fn transport_kind_text(lang: Lang, kind: TransportErrorKind) -> &'static str {
    let key = match kind {
        TransportErrorKind::Timeout => BillingCopy::Timeout,
        TransportErrorKind::Connect => BillingCopy::Connect,
        TransportErrorKind::Request => BillingCopy::Request,
        TransportErrorKind::Body => BillingCopy::Body,
    };
    t(lang, key)
}

fn custom_error_text(lang: Lang, error: CustomRangeError) -> &'static str {
    let key = match error {
        CustomRangeError::FromInvalid => BillingCopy::FromInvalid,
        CustomRangeError::ToInvalid => BillingCopy::ToInvalid,
        CustomRangeError::NegativeFrom => BillingCopy::NegativeFrom,
        CustomRangeError::NegativeTo => BillingCopy::NegativeTo,
        CustomRangeError::FromAfterTo => BillingCopy::FromAfterTo,
    };
    t(lang, key)
}

fn range_copy(range: UsageRange) -> BillingCopy {
    match range {
        UsageRange::All => BillingCopy::RangeAll,
        UsageRange::Last7Days => BillingCopy::Range7,
        UsageRange::Last30Days => BillingCopy::Range30,
        UsageRange::Custom => BillingCopy::RangeCustom,
    }
}

// ---------------------------------------------------------------------------
// 页面内三语小表（不改共享 i18n.rs；通用“重试/应用名”等复用 Msg）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BillingCopy {
    Title,
    Subtitle,
    Refresh,
    NoticeTitle,
    NoticeBody,
    NoticeBadge,
    RangeTitle,
    RangeAll,
    Range7,
    Range30,
    RangeCustom,
    RangeHint,
    CustomFromLabel,
    CustomToLabel,
    CustomFromPlaceholder,
    CustomToPlaceholder,
    CustomApply,
    CustomPendingHint,
    FromInvalid,
    ToInvalid,
    NegativeFrom,
    NegativeTo,
    FromAfterTo,
    ClockUnavailable,
    Loading,
    EmptyTitle,
    EmptyBody,
    ErrorHttpTitle,
    ErrorHttpBody,
    ErrorNetworkTitle,
    ErrorNetworkBody,
    ErrorAuthTitle,
    ErrorAuthBody,
    ErrorInvalidTitle,
    ErrorInvalidBody,
    ErrorUnsupportedTitle,
    ErrorUnsupportedBody,
    ErrorConfigTitle,
    ErrorConfigBody,
    ErrorTooLargeTitle,
    ErrorTooLargeBody,
    RangeEchoTitle,
    RangeUnboundedLower,
    RangeUnboundedUpper,
    RangeExact,
    UnboundedValue,
    TotalsTitle,
    TotalsTurns,
    TotalsInput,
    TotalsOutput,
    TotalsMissing,
    MissingWarning,
    DailyTitle,
    DailyEmpty,
    TurnsCount,
    DailyTotal,
    InOut,
    MissingShort,
    StatusTitle,
    StatusEmpty,
    ModelTitle,
    ModelEmpty,
    UnknownModel,
    StatusRunning,
    StatusCompleted,
    StatusFailed,
    StatusCancelled,
    Footer,
    Timeout,
    Connect,
    Request,
    Body,
    Details,
}

impl BillingCopy {
    #[cfg(test)]
    const ALL: &'static [BillingCopy] = &[
        Self::Title,
        Self::Subtitle,
        Self::Refresh,
        Self::NoticeTitle,
        Self::NoticeBody,
        Self::NoticeBadge,
        Self::RangeTitle,
        Self::RangeAll,
        Self::Range7,
        Self::Range30,
        Self::RangeCustom,
        Self::RangeHint,
        Self::CustomFromLabel,
        Self::CustomToLabel,
        Self::CustomFromPlaceholder,
        Self::CustomToPlaceholder,
        Self::CustomApply,
        Self::CustomPendingHint,
        Self::FromInvalid,
        Self::ToInvalid,
        Self::NegativeFrom,
        Self::NegativeTo,
        Self::FromAfterTo,
        Self::ClockUnavailable,
        Self::Loading,
        Self::EmptyTitle,
        Self::EmptyBody,
        Self::ErrorHttpTitle,
        Self::ErrorHttpBody,
        Self::ErrorNetworkTitle,
        Self::ErrorNetworkBody,
        Self::ErrorAuthTitle,
        Self::ErrorAuthBody,
        Self::ErrorInvalidTitle,
        Self::ErrorInvalidBody,
        Self::ErrorUnsupportedTitle,
        Self::ErrorUnsupportedBody,
        Self::ErrorConfigTitle,
        Self::ErrorConfigBody,
        Self::ErrorTooLargeTitle,
        Self::ErrorTooLargeBody,
        Self::RangeEchoTitle,
        Self::RangeUnboundedLower,
        Self::RangeUnboundedUpper,
        Self::RangeExact,
        Self::UnboundedValue,
        Self::TotalsTitle,
        Self::TotalsTurns,
        Self::TotalsInput,
        Self::TotalsOutput,
        Self::TotalsMissing,
        Self::MissingWarning,
        Self::DailyTitle,
        Self::DailyEmpty,
        Self::TurnsCount,
        Self::DailyTotal,
        Self::InOut,
        Self::MissingShort,
        Self::StatusTitle,
        Self::StatusEmpty,
        Self::ModelTitle,
        Self::ModelEmpty,
        Self::UnknownModel,
        Self::StatusRunning,
        Self::StatusCompleted,
        Self::StatusFailed,
        Self::StatusCancelled,
        Self::Footer,
        Self::Timeout,
        Self::Connect,
        Self::Request,
        Self::Body,
        Self::Details,
    ];

    /// `[zh-CN, en-US, ar]`。
    const fn texts(self) -> [&'static str; 3] {
        match self {
            Self::Title => ["用量", "Usage", "الاستخدام"],
            Self::Subtitle => [
                "按 UTC 统计的真实 token 用量。仅汇总已保存的回合；缺少 token 的回合单独标记，不做估算。",
                "Real token usage aggregated in UTC from saved turns. Turns without token counts are flagged separately and never estimated.",
                "استخدام حقيقي لرموز (tokens) مُجمَّع بتوقيت UTC من الجولات المحفوظة. الجولات التي تفتقد أعداد الرموز تُوسَم منفصلة ولا تُقدَّر إطلاقًا.",
            ],
            Self::Refresh => ["刷新", "Refresh", "تحديث"],
            Self::NoticeTitle => [
                "仅展示真实用量 · 未配置计费价格",
                "Real usage only · no billing prices configured",
                "استخدام حقيقي فقط · لم يتم تكوين أسعار للفوترة",
            ],
            Self::NoticeBody => [
                "当前没有价格表、币种或预算数据，因此本页不显示金额、费用、订阅或付款信息。下方数字全部来自服务端对已保存回合的汇总。",
                "No price table, currency, or budget data is configured, so this page shows no amounts, costs, subscriptions, or payments. Every number below comes from the server's aggregation of saved turns.",
                "لا توجد حاليًا جداول أسعار أو عملات أو ميزانيات، لذلك لا تعرض هذه الصفحة أي مبالغ أو تكاليف أو اشتراكات أو مدفوعات. جميع الأرقام أدناه ناتجة عن تجميع الخادم للجولات المحفوظة.",
            ],
            Self::NoticeBadge => ["未配置价格", "No prices configured", "بدون أسعار"],
            Self::RangeTitle => ["统计范围", "Time range", "الفترة الزمنية"],
            Self::RangeAll => ["全部", "All time", "كل الوقت"],
            Self::Range7 => ["近 7 天", "Last 7 days", "آخر 7 أيام"],
            Self::Range30 => ["近 30 天", "Last 30 days", "آخر 30 يومًا"],
            Self::RangeCustom => ["自定义", "Custom", "مخصص"],
            Self::RangeHint => [
                "近 7 天 / 近 30 天以点击时的当前时间向前计算。自定义区间使用 Unix 毫秒，左闭右开 [from, to)；留空表示该侧不设限。",
                "The 7-day and 30-day ranges are computed backwards from the current time at click time. Custom ranges use Unix milliseconds with a half-open [from, to) interval; leave a side blank for no bound.",
                "تُحسب آخر 7 أيام و30 يومًا بالرجوع من الوقت الحالي عند النقر. الفترة المخصصة بالمللي ثانية Unix وتشمل البداية وتستبعد النهاية [from, to)؛ اترك أحد الطرفين فارغًا لعدم تحديده.",
            ],
            Self::CustomFromLabel => [
                "起始（Unix ms，含）",
                "From (Unix ms, inclusive)",
                "البداية (مللي ثانية Unix، مشمولة)",
            ],
            Self::CustomToLabel => [
                "结束（Unix ms，不含）",
                "To (Unix ms, exclusive)",
                "النهاية (مللي ثانية Unix، غير مشمولة)",
            ],
            Self::CustomFromPlaceholder => [
                "留空 = 不设下限",
                "Blank = no lower bound",
                "اتركه فارغًا = بلا حد أدنى",
            ],
            Self::CustomToPlaceholder => [
                "留空 = 不设上限",
                "Blank = no upper bound",
                "اتركه فارغًا = بلا حد أعلى",
            ],
            Self::CustomApply => ["应用区间", "Apply range", "تطبيق الفترة"],
            Self::CustomPendingHint => [
                "应用后会按新的区间重新加载用量；无效区间不会发送请求。",
                "Applying reloads usage for the new range; an invalid range is never sent.",
                "سيُعاد تحميل الاستخدام وفق الفترة الجديدة بعد التطبيق؛ الفترة غير الصالحة لا تُرسل.",
            ],
            Self::FromInvalid => [
                "起始值必须是 Unix 毫秒整数。",
                "The from value must be an integer number of Unix milliseconds.",
                "قيمة البداية يجب أن تكون عددًا صحيحًا من مللي ثانية Unix.",
            ],
            Self::ToInvalid => [
                "结束值必须是 Unix 毫秒整数。",
                "The to value must be an integer number of Unix milliseconds.",
                "قيمة النهاية يجب أن تكون عددًا صحيحًا من مللي ثانية Unix.",
            ],
            Self::NegativeFrom => [
                "Unix 毫秒不能为负数（起始值）。",
                "Unix milliseconds cannot be negative (from value).",
                "لا يمكن أن تكون مللي ثانية Unix سالبة (قيمة البداية).",
            ],
            Self::NegativeTo => [
                "Unix 毫秒不能为负数（结束值）。",
                "Unix milliseconds cannot be negative (to value).",
                "لا يمكن أن تكون مللي ثانية Unix سالبة (قيمة النهاية).",
            ],
            Self::FromAfterTo => [
                "起始值不能大于结束值（区间为左闭右开 [from, to)）。",
                "The from value cannot be greater than the to value (the interval is half-open [from, to)).",
                "لا يجوز أن تكون البداية أكبر من النهاية (الفترة [from, to) تشمل البداية وتستبعد النهاية).",
            ],
            Self::ClockUnavailable => [
                "当前环境无法读取系统时间，无法计算近 7 天或近 30 天区间。请改用“全部”或自定义 Unix 毫秒区间，或由宿主注入时钟。",
                "This environment cannot read wall-clock time, so the 7-day and 30-day ranges cannot be computed. Use All or a custom Unix-ms range, or have the host inject a clock.",
                "لا تستطيع هذه البيئة قراءة وقت النظام، لذا يتعذّر حساب فترتي 7 أيام و30 يومًا. استخدم «كل الوقت» أو فترة مخصصة بالمللي ثانية Unix، أو زوّد الصفحة بساعة من المضيف.",
            ],
            Self::Loading => [
                "正在加载真实用量…",
                "Loading real usage…",
                "جارٍ تحميل الاستخدام الحقيقي…",
            ],
            Self::EmptyTitle => [
                "所选范围内没有用量记录",
                "No usage recorded in this range",
                "لا توجد سجلات استخدام في هذه الفترة",
            ],
            Self::EmptyBody => [
                "服务端在这个时间区间内没有找到任何回合。没有数据时不会显示示例数字；可以调整统计范围或稍后刷新。",
                "The server found no turns in this time range. No sample numbers are shown when there is no data; adjust the range or refresh later.",
                "لم يعثر الخادم على أي جولات ضمن هذه الفترة. عند غياب البيانات لا تُعرض أرقام تجريبية؛ يمكنك تغيير الفترة أو التحديث لاحقًا.",
            ],
            Self::ErrorHttpTitle => ["无法加载用量", "Couldn't load usage", "تعذّر تحميل الاستخدام"],
            Self::ErrorHttpBody => [
                "服务端返回 HTTP {status}。为避免误导，本页没有显示任何用量数字。",
                "The server returned HTTP {status}. No usage numbers are shown here to avoid misleading you.",
                "أعاد الخادم HTTP {status}. لم تُعرض أي أرقام استخدام هنا لتجنب التضليل.",
            ],
            Self::ErrorNetworkTitle => ["网络请求失败", "Network request failed", "فشل طلب الشبكة"],
            Self::ErrorNetworkBody => [
                "无法从服务端读取用量。请检查网络或网关后重试；本页没有显示任何用量数字。",
                "Couldn't read usage from the server. Check the network or gateway and retry; no usage numbers are shown here.",
                "تعذّرت قراءة الاستخدام من الخادم. تحقق من الشبكة أو البوابة ثم أعد المحاولة؛ لم تُعرض أي أرقام استخدام هنا.",
            ],
            Self::ErrorAuthTitle => ["需要登录", "Sign-in required", "يلزم تسجيل الدخول"],
            Self::ErrorAuthBody => [
                "登录状态无效或尚未登录，无法读取用量。请登录后重试。",
                "Your session is missing or no longer valid, so usage cannot be read. Sign in and retry.",
                "جلسة الدخول غير صالحة أو لم تسجّل الدخول بعد، لذا لا يمكن قراءة الاستخدام. سجّل الدخول ثم أعد المحاولة.",
            ],
            Self::ErrorInvalidTitle => [
                "用量响应无法解析",
                "Usage response couldn't be parsed",
                "تعذّر تحليل استجابة الاستخدام",
            ],
            Self::ErrorInvalidBody => [
                "服务端返回了无法识别的用量数据，本页没有显示任何数字。",
                "The server returned usage data this page couldn't recognize, so no numbers are shown.",
                "أعاد الخادم بيانات استخدام غير معروفة، لذلك لم تُعرض أي أرقام في هذه الصفحة.",
            ],
            Self::ErrorUnsupportedTitle => [
                "当前客户端不支持用量查询",
                "This client doesn't support usage queries",
                "العميل الحالي لا يدعم استعلام الاستخدام",
            ],
            Self::ErrorUnsupportedBody => [
                "这个客户端实现没有提供用量接口，因此没有可显示的用量。",
                "This client implementation does not provide the usage endpoint, so there is no usage to show.",
                "هذا التنفيذ للعميل لا يوفّر واجهة الاستخدام، لذلك لا يوجد استخدام لعرضه.",
            ],
            Self::ErrorConfigTitle => [
                "客户端配置错误",
                "Client configuration error",
                "خطأ في إعداد العميل",
            ],
            Self::ErrorConfigBody => [
                "客户端配置无效，无法请求用量。请修正配置后重试。",
                "The client configuration is invalid, so usage cannot be requested. Fix the configuration and retry.",
                "إعداد العميل غير صالح، لذا تعذّر طلب الاستخدام. صحّح الإعداد ثم أعد المحاولة.",
            ],
            Self::ErrorTooLargeTitle => [
                "用量响应过大",
                "Usage response is too large",
                "استجابة الاستخدام كبيرة جدًا",
            ],
            Self::ErrorTooLargeBody => [
                "服务端响应的用量数据超出大小限制，已拒绝显示。",
                "The usage data returned by the server exceeded the size limit and was not displayed.",
                "تجاوزت بيانات الاستخدام التي أعادها الخادم حدّ الحجم، فلم تُعرض.",
            ],
            Self::RangeEchoTitle => [
                "统计区间（UTC，左闭右开）",
                "Reported range (UTC, half-open)",
                "الفترة الإحصائية (UTC، تشمل البداية وتستبعد النهاية)",
            ],
            Self::RangeUnboundedLower => ["不设下限", "no lower bound", "بلا حد أدنى"],
            Self::RangeUnboundedUpper => ["不设上限", "no upper bound", "بلا حد أعلى"],
            Self::RangeExact => [
                "Unix ms：from {from} · to {to}",
                "Unix ms: from {from} · to {to}",
                "مللي ثانية Unix: from {from} · to {to}",
            ],
            Self::UnboundedValue => ["不限", "unbounded", "غير محدود"],
            Self::TotalsTitle => ["总量", "Totals", "الإجمالي"],
            Self::TotalsTurns => ["回合数", "Turns", "عدد الجولات"],
            Self::TotalsInput => ["输入 token", "Input tokens", "رموز الإدخال"],
            Self::TotalsOutput => ["输出 token", "Output tokens", "رموز الإخراج"],
            Self::TotalsMissing => [
                "缺少 token 的回合",
                "Turns missing tokens",
                "جولات تفتقد الرموز",
            ],
            Self::MissingWarning => [
                "有 {n} 个回合缺少 token 记录。输入/输出合计只包含已保存的数值，缺口没有估算。",
                "{n} turns are missing token counts. Input/output sums include only stored values; the gap is not estimated.",
                "هناك {n} جولة تفتقد سجلات الرموز. تشمل مجاميع الإدخال والإخراج القيم المحفوظة فقط، دون تقدير للنقص.",
            ],
            Self::DailyTitle => ["按 UTC 日期", "By UTC day", "حسب يوم UTC"],
            Self::DailyEmpty => [
                "此区间没有按日分桶数据。",
                "No daily buckets in this range.",
                "لا توجد تجميعات يومية في هذه الفترة.",
            ],
            Self::TurnsCount => ["回合：{n}", "Turns: {n}", "الجولات: {n}"],
            Self::DailyTotal => ["合计 {n} token", "Total {n} tokens", "الإجمالي {n} رمز"],
            Self::InOut => [
                "输入 {input} · 输出 {output}",
                "Input {input} · Output {output}",
                "الإدخال {input} · الإخراج {output}",
            ],
            Self::MissingShort => ["缺少 token：{n}", "{n} missing tokens", "رموز ناقصة: {n}"],
            Self::StatusTitle => ["按状态", "By status", "حسب الحالة"],
            Self::StatusEmpty => [
                "此区间没有按状态分桶数据。",
                "No status buckets in this range.",
                "لا توجد تجميعات حسب الحالة في هذه الفترة.",
            ],
            Self::ModelTitle => ["按模型", "By model", "حسب النموذج"],
            Self::ModelEmpty => [
                "此区间没有按模型分桶数据。",
                "No model buckets in this range.",
                "لا توجد تجميعات حسب النموذج في هذه الفترة.",
            ],
            Self::UnknownModel => ["未记录模型", "No model recorded", "لم يُسجَّل نموذج"],
            Self::StatusRunning => ["运行中", "Running", "قيد التشغيل"],
            Self::StatusCompleted => ["已完成", "Completed", "مكتمل"],
            Self::StatusFailed => ["失败", "Failed", "فشل"],
            Self::StatusCancelled => ["已取消", "Cancelled", "ملغى"],
            Self::Footer => [
                "数据来自当前账号已保存的真实回合；所有时间分桶均使用 UTC，缺少的计量值不会估算，也不会补成假数字。",
                "Data comes from the current account's saved turns. All time buckets use UTC; missing measurements are never estimated or filled with fake numbers.",
                "تأتي البيانات من الجولات الحقيقية المحفوظة للحساب الحالي. جميع التجميعات الزمنية بتوقيت UTC، والقيم الناقصة لا تُقدَّر ولا تُملأ بأرقام وهمية.",
            ],
            Self::Timeout => ["请求超时", "Request timed out", "انتهت مهلة الطلب"],
            Self::Connect => [
                "无法连接服务端",
                "Could not connect to the server",
                "تعذّر الاتصال بالخادم",
            ],
            Self::Request => [
                "请求发送失败",
                "Could not send the request",
                "فشل إرسال الطلب",
            ],
            Self::Body => [
                "响应读取中断",
                "Reading the response was interrupted",
                "انقطع قراءة الاستجابة",
            ],
            Self::Details => ["详情", "Details", "التفاصيل"],
        }
    }
}

fn t(lang: Lang, key: BillingCopy) -> &'static str {
    let [zh, en, ar] = key.texts();
    match lang {
        Lang::ZhCn => zh,
        Lang::EnUs => en,
        Lang::Ar => ar,
    }
}

/// 用命名参数填充页面内文案模板（模板来自 [`BillingCopy`]，不是 `format!` 字面量）。
fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut rendered = template.to_owned();
    for (name, value) in args {
        rendered = rendered.replace(&format!("{{{name}}}"), value);
    }
    rendered
}

// ---------------------------------------------------------------------------
// 渲染：自由函数（只读 palette/lang/cx）
// ---------------------------------------------------------------------------

fn section_card(
    id: &'static str,
    palette: DshPalette,
    lang: Lang,
    title: BillingCopy,
    body: AnyElement,
) -> AnyElement {
    div()
        .id(id)
        .accessibility_id(id)
        .role(Role::Region)
        .aria_label(t(lang, title))
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_12))
        .p(px(DSH_SPACE_16))
        .rounded(px(DSH_RADIUS_XL))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_1))
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(t(lang, title)),
        )
        .child(body)
        .into_any_element()
}

fn hairline(palette: DshPalette) -> AnyElement {
    div()
        .w_full()
        .h(px(DSH_HAIRLINE_WIDTH))
        .bg(color(palette.border.l1))
        .into_any_element()
}

fn small_note(palette: DshPalette, lang: Lang, key: BillingCopy) -> AnyElement {
    apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.secondary)),
        DSH_TYPE_SMALL,
    )
    .child(t(lang, key))
    .into_any_element()
}

fn notice_block(cx: &App, palette: DshPalette, lang: Lang) -> AnyElement {
    div()
        .id("billing.notice")
        .accessibility_id("billing.notice")
        .role(Role::Note)
        .aria_label(format!(
            "{} {}",
            t(lang, BillingCopy::NoticeTitle),
            t(lang, BillingCopy::NoticeBody)
        ))
        .flex_row_dir(cx)
        .items_start()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_10))
        .p(px(DSH_SPACE_12))
        .rounded(px(DSH_RADIUS_XL))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_1))
        .child(
            div().flex_none().pt(px(2.0)).child(
                Icon::new(IconKind::Info)
                    .size(16.0)
                    .color(color(palette.label.secondary)),
            ),
        )
        .child(
            div()
                .v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(DSH_SPACE_4))
                .child(
                    div()
                        .flex_row_dir(cx)
                        .flex_wrap()
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap(px(DSH_SPACE_8))
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.primary)),
                                DSH_TYPE_CONTROL_STRONG,
                            )
                            .child(t(lang, BillingCopy::NoticeTitle)),
                        )
                        .child(
                            Badge::new(palette, t(lang, BillingCopy::NoticeBadge))
                                .tone(BadgeTone::Neutral),
                        ),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(t(lang, BillingCopy::NoticeBody)),
                ),
        )
        .into_any_element()
}

fn loading_block(cx: &App, palette: DshPalette, lang: Lang) -> AnyElement {
    div()
        .id("billing.loading")
        .accessibility_id("billing.loading")
        .role(Role::Status)
        .aria_label(t(lang, BillingCopy::Loading))
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_12))
        .p(px(DSH_SPACE_16))
        .rounded(px(DSH_RADIUS_XL))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_1))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .child(
                    Icon::new(IconKind::Clock)
                        .size(16.0)
                        .color(color(palette.label.secondary)),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(t(lang, BillingCopy::Loading)),
                ),
        )
        .child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_12))
                .children((0..4).map(|_| {
                    div()
                        .flex_1()
                        .min_w(px(140.0))
                        .h(px(72.0))
                        .rounded(px(DSH_RADIUS_LG))
                        .bg(color(palette.bg.skeleton))
                        .into_any_element()
                })),
        )
        .into_any_element()
}

fn range_echo_card(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    from: Option<i64>,
    to: Option<i64>,
) -> AnyElement {
    let (human, exact) = range_echo_texts(lang, from, to);
    div()
        .id("billing.range-echo")
        .accessibility_id("billing.range-echo")
        .role(Role::Group)
        .aria_label(format!(
            "{} {} {}",
            t(lang, BillingCopy::RangeEchoTitle),
            human,
            exact
        ))
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_4))
        .p(px(DSH_SPACE_12))
        .rounded(px(DSH_RADIUS_MD))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l1))
        .bg(color(palette.bg.layer_1))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .child(
                    Icon::new(IconKind::Clock)
                        .size(14.0)
                        .color(color(palette.label.secondary)),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(t(lang, BillingCopy::RangeEchoTitle)),
                ),
        )
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(human),
        )
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(exact),
        )
        .into_any_element()
}

fn stat_tile(
    _cx: &App,
    palette: DshPalette,
    lang: Lang,
    label: BillingCopy,
    value: String,
    value_color: &'static str,
) -> AnyElement {
    div()
        .v_flex()
        .flex_1()
        .min_w(px(150.0))
        .gap(px(DSH_SPACE_6))
        .p(px(DSH_SPACE_12))
        .rounded(px(DSH_RADIUS_LG))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_2))
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(t(lang, label)),
        )
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(value_color)),
                DSH_TYPE_TITLE_L,
            )
            .child(value),
        )
        .into_any_element()
}

fn warning_note(cx: &App, palette: DshPalette, _lang: Lang, text: String) -> AnyElement {
    div()
        .id("billing.missing-warning")
        .accessibility_id("billing.missing-warning")
        .role(Role::Note)
        .aria_label(text.clone())
        .flex_row_dir(cx)
        .items_start()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_8))
        .p(px(DSH_SPACE_10))
        .rounded(px(DSH_RADIUS_MD))
        .bg(color(palette.state.warn_tertiary))
        .child(
            div().flex_none().pt(px(1.0)).child(
                Icon::new(IconKind::TriangleAlert)
                    .size(16.0)
                    .color(color(palette.accessible.warning)),
            ),
        )
        .child(
            apply_type(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_SMALL,
            )
            .child(text),
        )
        .into_any_element()
}

fn totals_card(cx: &App, palette: DshPalette, lang: Lang, total: &UsageTotals) -> AnyElement {
    let missing_high = total.turns_missing_tokens > 0;
    let tiles = [
        (
            BillingCopy::TotalsTurns,
            format_count(total.turns.into()),
            palette.label.primary,
        ),
        (
            BillingCopy::TotalsInput,
            format_count(total.input_tokens.into()),
            palette.label.primary,
        ),
        (
            BillingCopy::TotalsOutput,
            format_count(total.output_tokens.into()),
            palette.label.primary,
        ),
        (
            BillingCopy::TotalsMissing,
            format_count(total.turns_missing_tokens.into()),
            if missing_high {
                palette.accessible.warning
            } else {
                palette.label.primary
            },
        ),
    ]
    .into_iter()
    .map(|(label, value, value_color)| stat_tile(cx, palette, lang, label, value, value_color))
    .collect::<Vec<_>>();
    let mut body = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_12))
        .child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_12))
                .children(tiles),
        );
    if missing_high {
        body = body.child(warning_note(
            cx,
            palette,
            lang,
            fill(
                t(lang, BillingCopy::MissingWarning),
                &[("n", &format_count(total.turns_missing_tokens.into()))],
            ),
        ));
    }
    section_card(
        "billing.section.totals",
        palette,
        lang,
        BillingCopy::TotalsTitle,
        body.into_any_element(),
    )
}

fn daily_row(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    day: &UsageDay,
    max_tokens: u128,
) -> AnyElement {
    let total = sum_tokens(day.input_tokens, day.output_tokens);
    let ratio = if max_tokens == 0 {
        0.0
    } else {
        (total as f64 / max_tokens as f64).clamp(0.0, 1.0) as f32
    };
    let turns_text = fill(
        t(lang, BillingCopy::TurnsCount),
        &[("n", &format_count(day.turns.into()))],
    );
    let input_text = format_count(day.input_tokens.into());
    let output_text = format_count(day.output_tokens.into());
    let in_out = fill(
        t(lang, BillingCopy::InOut),
        &[("input", &input_text), ("output", &output_text)],
    );
    let total_text = fill(
        t(lang, BillingCopy::DailyTotal),
        &[("n", &format_count(total))],
    );
    let caption = format!("{in_out} · {total_text}");
    let aria = format!("{} · {} · {}", day.date, turns_text, caption);

    let mut caption_row = div()
        .flex_row_dir(cx)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_8))
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(caption),
        );
    if day.turns_missing_tokens > 0 {
        caption_row = caption_row.child(
            Badge::new(
                palette,
                fill(
                    t(lang, BillingCopy::MissingShort),
                    &[("n", &format_count(day.turns_missing_tokens.into()))],
                ),
            )
            .tone(BadgeTone::Warning),
        );
    }

    div()
        .id(format!("billing.day.{}", day.date))
        .accessibility_id(format!("billing.day.{}", day.date))
        .role(Role::Group)
        .aria_label(aria)
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_6))
        .child(
            div()
                .flex_row_dir(cx)
                .items_start()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .child(
                    apply_type(
                        div().flex_none().text_color(color(palette.label.primary)),
                        DSH_TYPE_COMPACT_STRONG,
                    )
                    .child(day.date.clone()),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(turns_text),
                ),
        )
        .child(
            div()
                .h(px(8.0))
                .w_full()
                .rounded_full()
                .bg(color(palette.bg.layer_2))
                .overflow_hidden()
                .when(ratio > 0.0, |this| {
                    this.child(
                        div()
                            .h_full()
                            .w(relative(ratio))
                            .rounded_full()
                            .bg(color(palette.state.business_primary)),
                    )
                }),
        )
        .child(caption_row)
        .into_any_element()
}

fn daily_card(cx: &App, palette: DshPalette, lang: Lang, days: &[UsageDay]) -> AnyElement {
    if days.is_empty() {
        return section_card(
            "billing.section.days",
            palette,
            lang,
            BillingCopy::DailyTitle,
            small_note(palette, lang, BillingCopy::DailyEmpty),
        );
    }
    let max_tokens = days
        .iter()
        .map(|day| sum_tokens(day.input_tokens, day.output_tokens))
        .max()
        .unwrap_or(0);
    let rows = days
        .iter()
        .map(|day| daily_row(cx, palette, lang, day, max_tokens))
        .collect::<Vec<_>>();
    section_card(
        "billing.section.days",
        palette,
        lang,
        BillingCopy::DailyTitle,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .children(rows)
            .into_any_element(),
    )
}

/// 单个状态/模型分桶的四个计数（与 [`UsageStatusBucket`] / [`UsageModelBucket`] 字段一致）。
struct BucketCounts {
    turns: u64,
    input: u64,
    output: u64,
    missing: u64,
}

fn bucket_row(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    leading: AnyElement,
    counts: &BucketCounts,
) -> AnyElement {
    let mut bottom = div()
        .flex_row_dir(cx)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_8))
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(fill(
                t(lang, BillingCopy::InOut),
                &[
                    ("input", &format_count(counts.input.into())),
                    ("output", &format_count(counts.output.into())),
                ],
            )),
        );
    if counts.missing > 0 {
        bottom = bottom.child(
            Badge::new(
                palette,
                fill(
                    t(lang, BillingCopy::MissingShort),
                    &[("n", &format_count(counts.missing.into()))],
                ),
            )
            .tone(BadgeTone::Warning),
        );
    }
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_4))
        .child(
            div()
                .flex_row_dir(cx)
                .items_start()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_10))
                .child(div().flex_1().min_w_0().child(leading))
                .child(
                    apply_type(
                        div()
                            .flex_none()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(fill(
                        t(lang, BillingCopy::TurnsCount),
                        &[("n", &format_count(counts.turns.into()))],
                    )),
                ),
        )
        .child(bottom)
        .into_any_element()
}

fn status_card(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    buckets: &[UsageStatusBucket],
) -> AnyElement {
    if buckets.is_empty() {
        return section_card(
            "billing.section.status",
            palette,
            lang,
            BillingCopy::StatusTitle,
            small_note(palette, lang, BillingCopy::StatusEmpty),
        );
    }
    let mut rows = Vec::new();
    for (index, bucket) in buckets.iter().enumerate() {
        if index > 0 {
            rows.push(hairline(palette));
        }
        let leading = div()
            .flex_row_dir(cx)
            .items_center()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .size(px(6.0))
                    .flex_none()
                    .rounded_full()
                    .bg(color(status_dot_color(palette, &bucket.status))),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(status_text(lang, &bucket.status)),
            )
            .into_any_element();
        rows.push(bucket_row(
            cx,
            palette,
            lang,
            leading,
            &BucketCounts {
                turns: bucket.turns,
                input: bucket.input_tokens,
                output: bucket.output_tokens,
                missing: bucket.turns_missing_tokens,
            },
        ));
    }
    section_card(
        "billing.section.status",
        palette,
        lang,
        BillingCopy::StatusTitle,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .children(rows)
            .into_any_element(),
    )
}

fn model_card(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    buckets: &[UsageModelBucket],
) -> AnyElement {
    if buckets.is_empty() {
        return section_card(
            "billing.section.models",
            palette,
            lang,
            BillingCopy::ModelTitle,
            small_note(palette, lang, BillingCopy::ModelEmpty),
        );
    }
    let mut rows = Vec::new();
    for (index, bucket) in buckets.iter().enumerate() {
        if index > 0 {
            rows.push(hairline(palette));
        }
        let recorded = bucket
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let leading = apply_type(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(if recorded.is_some() {
                    palette.label.primary
                } else {
                    palette.label.secondary
                })),
            DSH_TYPE_CONTROL_STRONG,
        )
        .child(
            recorded
                .map(str::to_owned)
                .unwrap_or_else(|| t(lang, BillingCopy::UnknownModel).to_owned()),
        )
        .into_any_element();
        rows.push(bucket_row(
            cx,
            palette,
            lang,
            leading,
            &BucketCounts {
                turns: bucket.turns,
                input: bucket.input_tokens,
                output: bucket.output_tokens,
                missing: bucket.turns_missing_tokens,
            },
        ));
    }
    section_card(
        "billing.section.models",
        palette,
        lang,
        BillingCopy::ModelTitle,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .children(rows)
            .into_any_element(),
    )
}

fn footer_block(cx: &App, palette: DshPalette, lang: Lang) -> AnyElement {
    div()
        .flex_row_dir(cx)
        .items_start()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_6))
        .pt(px(DSH_SPACE_4))
        .child(
            div().flex_none().pt(px(2.0)).child(
                Icon::new(IconKind::Info)
                    .size(12.0)
                    .color(color(palette.label.tertiary)),
            ),
        )
        .child(
            apply_type(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(t(lang, BillingCopy::Footer)),
        )
        .into_any_element()
}

fn empty_content(
    cx: &App,
    palette: DshPalette,
    lang: Lang,
    from: Option<i64>,
    to: Option<i64>,
) -> AnyElement {
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_12))
        .child(range_echo_card(cx, palette, lang, from, to))
        .child(
            div()
                .id("billing.empty")
                .accessibility_id("billing.empty")
                .role(Role::Status)
                .aria_label(format!(
                    "{} {}",
                    t(lang, BillingCopy::EmptyTitle),
                    t(lang, BillingCopy::EmptyBody)
                ))
                .v_flex()
                .items_center()
                .justify_center()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .p(px(DSH_SPACE_24))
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
                            Icon::new(IconKind::Database)
                                .size(22.0)
                                .color(color(palette.label.secondary)),
                        ),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_TITLE_M,
                    )
                    .child(t(lang, BillingCopy::EmptyTitle)),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .max_w(px(520.0))
                            .min_w_0()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(t(lang, BillingCopy::EmptyBody)),
                ),
        )
        .into_any_element()
}

fn ready_content(cx: &App, palette: DshPalette, lang: Lang, summary: &UsageSummary) -> AnyElement {
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_16))
        .child(range_echo_card(cx, palette, lang, summary.from, summary.to))
        .child(totals_card(cx, palette, lang, &summary.total))
        .child(daily_card(cx, palette, lang, &summary.days))
        .child(status_card(cx, palette, lang, &summary.by_status))
        .child(model_card(cx, palette, lang, &summary.by_model))
        .into_any_element()
}

fn custom_field(
    palette: DshPalette,
    lang: Lang,
    id: &'static str,
    label: BillingCopy,
    input: &Entity<InputState>,
) -> AnyElement {
    div()
        .v_flex()
        .flex_1()
        .min_w(px(180.0))
        .gap(px(DSH_SPACE_4))
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(t(lang, label)),
        )
        .child(
            InputField::new(input, palette)
                .aria_label(t(lang, label))
                .accessibility_id(id)
                .prefix(
                    Icon::new(IconKind::Clock)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                ),
        )
        .into_any_element()
}

fn error_copy(
    palette: DshPalette,
    lang: Lang,
    failure: &UsageFailure,
) -> (&'static str, String, IconKind, &'static str) {
    match failure {
        UsageFailure::Unauthenticated(_) => (
            t(lang, BillingCopy::ErrorAuthTitle),
            t(lang, BillingCopy::ErrorAuthBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.warning,
        ),
        UsageFailure::Http { status, .. } => (
            t(lang, BillingCopy::ErrorHttpTitle),
            fill(
                t(lang, BillingCopy::ErrorHttpBody),
                &[("status", &status.to_string())],
            ),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
        UsageFailure::Network { .. } => (
            t(lang, BillingCopy::ErrorNetworkTitle),
            t(lang, BillingCopy::ErrorNetworkBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
        UsageFailure::InvalidResponse(_) => (
            t(lang, BillingCopy::ErrorInvalidTitle),
            t(lang, BillingCopy::ErrorInvalidBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
        UsageFailure::Unsupported(_) => (
            t(lang, BillingCopy::ErrorUnsupportedTitle),
            t(lang, BillingCopy::ErrorUnsupportedBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
        UsageFailure::Config(_) => (
            t(lang, BillingCopy::ErrorConfigTitle),
            t(lang, BillingCopy::ErrorConfigBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
        UsageFailure::ResponseTooLarge { .. } => (
            t(lang, BillingCopy::ErrorTooLargeTitle),
            t(lang, BillingCopy::ErrorTooLargeBody).to_owned(),
            IconKind::CircleAlert,
            palette.accessible.error,
        ),
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

struct CustomRangeInputs {
    from: Entity<InputState>,
    to: Entity<InputState>,
    placeholder_lang: Lang,
    _subscriptions: Vec<Subscription>,
}

/// 独立的 Billing / Usage 页面实体（桌面与 wasm 共用，不依赖 `AppShell`）。
///
/// 页面首次渲染时自动发起一次初始加载；主题、语言由宿主同步；数据只来自注入的
/// [`ChironClient`] / [`UsageDataSource`]。
pub struct BillingPage {
    source: Arc<dyn UsageDataSource>,
    clock: Arc<dyn UsageClock>,
    theme: DshTheme,
    lang: Lang,
    controller: UsageController,
    initial_load_started: bool,
    task: Option<Task<()>>,
    custom_inputs: Option<CustomRangeInputs>,
}

impl BillingPage {
    /// 用自定义数据源与时钟创建页面（测试/嵌入使用）。
    pub fn with_clock(
        source: Arc<dyn UsageDataSource>,
        theme: DshTheme,
        lang: Lang,
        clock: Arc<dyn UsageClock>,
    ) -> Self {
        Self {
            source,
            clock,
            theme,
            lang,
            controller: UsageController::new(),
            initial_load_started: false,
            task: None,
            custom_inputs: None,
        }
    }

    /// 用任意 [`UsageDataSource`] 创建页面（默认系统时钟）。
    pub fn new(source: Arc<dyn UsageDataSource>, theme: DshTheme, lang: Lang) -> Self {
        Self::with_clock(source, theme, lang, Arc::new(SystemUsageClock))
    }

    /// 用真实 `ChironClient` 创建页面：内部包装为 [`ClientUsageSource`]（默认系统时钟）。
    pub fn with_client(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::new(Arc::new(ClientUsageSource::new(client)), theme, lang)
    }

    /// 用真实 `ChironClient` + 宿主注入的时钟创建页面（wasm 宿主从 `Date.now()` 提供）。
    pub fn with_client_and_clock(
        client: Arc<dyn ChironClient>,
        theme: DshTheme,
        lang: Lang,
        clock: Arc<dyn UsageClock>,
    ) -> Self {
        Self::with_clock(Arc::new(ClientUsageSource::new(client)), theme, lang, clock)
    }

    /// 当前主题。
    pub fn dsh_theme(&self) -> DshTheme {
        self.theme
    }

    /// 同步主题（深/浅色）。调用方更新后负责 notify。
    pub fn set_theme(&mut self, theme: DshTheme) {
        self.theme = theme;
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 同步语言（zh-CN / en-US / ar）。调用方更新后负责 notify。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 只读控制器（查询加载阶段、选中范围、服务端回显等）。
    pub fn controller(&self) -> &UsageController {
        &self.controller
    }

    /// 启动首次加载（幂等）。首次 `render` 会自动调用；Shell 也可在挂载后显式调用。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.initial_load_started {
            return;
        }
        self.initial_load_started = true;
        let now = self.clock.now_ms();
        let request = self.controller.initial_request(now);
        self.launch(request, cx);
    }

    fn launch(&mut self, request: Option<UsageRequest>, cx: &mut Context<Self>) {
        let Some(request) = request else {
            return;
        };
        // 新请求取代旧任务：丢弃旧 Task 会取消其 future；即使结果已到达，控制器也会按世代号拒绝。
        let source = self.source.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = source.fetch_usage(request.query()).await;
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_result(&request, result) {
                    cx.notify();
                }
            });
        });
        self.task = Some(task);
        cx.notify();
    }

    fn sync_custom_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.custom_inputs.is_none() {
            let lang = self.lang;
            let from_value = self.controller.custom_from().to_owned();
            let to_value = self.controller.custom_to().to_owned();
            let from_placeholder = t(lang, BillingCopy::CustomFromPlaceholder);
            let to_placeholder = t(lang, BillingCopy::CustomToPlaceholder);
            let from = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(from_placeholder)
                    .default_value(from_value)
            });
            let to = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(to_placeholder)
                    .default_value(to_value)
            });
            let from_subscription =
                cx.subscribe(&from, |this: &mut Self, state, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = state.read(cx).value().to_string();
                        this.controller.set_custom_from(value);
                        cx.notify();
                    }
                });
            let to_subscription =
                cx.subscribe(&to, |this: &mut Self, state, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = state.read(cx).value().to_string();
                        this.controller.set_custom_to(value);
                        cx.notify();
                    }
                });
            self.custom_inputs = Some(CustomRangeInputs {
                from,
                to,
                placeholder_lang: lang,
                _subscriptions: vec![from_subscription, to_subscription],
            });
            return;
        }
        let Some(inputs) = self.custom_inputs.as_mut() else {
            return;
        };
        if inputs.placeholder_lang != self.lang {
            let lang = self.lang;
            let from_placeholder = t(lang, BillingCopy::CustomFromPlaceholder);
            let to_placeholder = t(lang, BillingCopy::CustomToPlaceholder);
            let from = inputs.from.clone();
            let to = inputs.to.clone();
            inputs.placeholder_lang = lang;
            cx.defer_in(window, move |_page, window, cx| {
                from.update(cx, |state, cx| {
                    state.set_placeholder(from_placeholder, window, cx);
                });
                to.update(cx, |state, cx| {
                    state.set_placeholder(to_placeholder, window, cx);
                });
            });
        }
    }

    fn header_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.theme.palette;
        let lang = self.lang;
        let loading = self.controller.phase().is_loading();
        let refresh = Button::outline("billing.refresh", palette)
            .label(t(lang, BillingCopy::Refresh))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .disabled(loading)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let now = this.clock.now_ms();
                let request = this.controller.refresh(now);
                this.launch(request, cx);
            }));
        div()
            .flex_row_dir(cx)
            .flex_wrap()
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w(px(200.0))
                    .gap(px(DSH_SPACE_6))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(tr(lang, Msg::AppName)),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_H1,
                        )
                        .child(t(lang, BillingCopy::Title)),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_BODY,
                        )
                        .child(t(lang, BillingCopy::Subtitle)),
                    ),
            )
            .child(div().flex_none().pt(px(2.0)).child(refresh))
            .into_any_element()
    }

    fn range_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.theme.palette;
        let lang = self.lang;
        let selected = self.controller.selected_range();
        let pills = UsageRange::ALL
            .into_iter()
            .map(|range| {
                Pill::new(
                    format!("billing.range.{}", range.id()),
                    palette,
                    t(lang, range_copy(range)),
                )
                .active(selected == range)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let now = this.clock.now_ms();
                    let request = this.controller.select_range(range, now);
                    this.launch(request, cx);
                }))
                .into_any_element()
            })
            .collect::<Vec<_>>();
        let mut body = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .children(pills),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(t(lang, BillingCopy::RangeHint)),
            );
        if selected == UsageRange::Custom
            && let Some(inputs) = self.custom_inputs.as_ref()
        {
            let from = inputs.from.clone();
            let to = inputs.to.clone();
            body = body.child(self.custom_form_block(&from, &to, cx));
        }
        if let Some(problem) = self.controller.range_problem() {
            let (text, tone) = match problem {
                RangeProblem::Invalid(error) => (
                    custom_error_text(lang, error).to_owned(),
                    palette.accessible.error,
                ),
                RangeProblem::ClockUnavailable => (
                    t(lang, BillingCopy::ClockUnavailable).to_owned(),
                    palette.accessible.warning,
                ),
            };
            body = body.child(
                div()
                    .id("billing.range-problem")
                    .accessibility_id("billing.range-problem")
                    .role(Role::Alert)
                    .aria_label(text.clone())
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(tone)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text),
                    ),
            );
        }
        section_card(
            "billing.section.range",
            palette,
            lang,
            BillingCopy::RangeTitle,
            body.into_any_element(),
        )
    }

    fn custom_form_block(
        &self,
        from: &Entity<InputState>,
        to: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.theme.palette;
        let lang = self.lang;
        let apply = Button::primary("billing.custom.apply", palette)
            .label(t(lang, BillingCopy::CustomApply))
            .size(ButtonSize::Sm)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let request = this.controller.apply_custom();
                this.launch(request, cx);
            }));
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                div()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_end()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_10))
                    .child(custom_field(
                        palette,
                        lang,
                        "billing.custom.from",
                        BillingCopy::CustomFromLabel,
                        from,
                    ))
                    .child(custom_field(
                        palette,
                        lang,
                        "billing.custom.to",
                        BillingCopy::CustomToLabel,
                        to,
                    ))
                    .child(div().flex_none().child(apply)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(t(lang, BillingCopy::CustomPendingHint)),
            )
            .into_any_element()
    }

    fn error_block(&self, failure: &UsageFailure, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.theme.palette;
        let lang = self.lang;
        let (title, body, icon, icon_color) = error_copy(palette, lang, failure);
        let mut details: Vec<String> = Vec::new();
        match failure {
            UsageFailure::Unauthenticated(message) => {
                if !message.trim().is_empty() {
                    details.push(message.clone());
                }
            }
            UsageFailure::Http { code, message, .. } => {
                if let Some(code) = code {
                    details.push(format!("code: {code}"));
                }
                if let Some(message) = message
                    && !message.trim().is_empty()
                {
                    details.push(message.clone());
                }
            }
            UsageFailure::Network { kind, message } => {
                let mut line = kind
                    .map(|kind| transport_kind_text(lang, kind).to_owned())
                    .unwrap_or_default();
                if !message.trim().is_empty() {
                    if !line.is_empty() {
                        line.push_str(": ");
                    }
                    line.push_str(message);
                }
                if !line.is_empty() {
                    details.push(line);
                }
            }
            UsageFailure::InvalidResponse(message)
            | UsageFailure::Unsupported(message)
            | UsageFailure::Config(message) => {
                if !message.trim().is_empty() {
                    details.push(message.clone());
                }
            }
            UsageFailure::ResponseTooLarge { limit } => {
                details.push(format!("limit: {limit} bytes"));
            }
        }
        let retry = Button::primary("billing.error.retry", palette)
            .label(tr(lang, Msg::Retry))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let now = this.clock.now_ms();
                let request = this.controller.retry(now);
                this.launch(request, cx);
            }));
        let mut column = div()
            .v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(body.clone()),
            );
        for detail in details {
            column = column.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(format!("{}: {}", t(lang, BillingCopy::Details), detail)),
            );
        }
        column = column.child(div().pt(px(DSH_SPACE_2)).child(retry));
        div()
            .id("billing.error")
            .accessibility_id("billing.error")
            .role(Role::Alert)
            .aria_label(format!("{title}. {body}"))
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_none()
                    .pt(px(2.0))
                    .child(Icon::new(icon).size(18.0).color(color(icon_color))),
            )
            .child(column)
            .into_any_element()
    }

    fn body_block(&self, phase: &UsagePhase, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.theme.palette;
        let lang = self.lang;
        match phase {
            UsagePhase::Idle | UsagePhase::Loading => loading_block(cx, palette, lang),
            UsagePhase::Failed(failure) => self.error_block(failure, cx),
            UsagePhase::Ready(summary) if summary.total.turns == 0 => {
                empty_content(cx, palette, lang, summary.from, summary.to)
            }
            UsagePhase::Ready(summary) => ready_content(cx, palette, lang, summary),
        }
    }
}

impl Render for BillingPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_custom_inputs(&mut *window, cx);
        self.ensure_loaded(cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let phase = self.controller.phase().clone();
        let header = self.header_block(cx);
        let range = self.range_block(cx);
        let body = self.body_block(&phase, cx);
        div()
            .id("billing-page")
            .accessibility_id("billing-page")
            .role(Role::Region)
            .aria_label(t(lang, BillingCopy::Title))
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .min_w_0()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(BILLING_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_24))
                    .px(px(DSH_SPACE_24))
                    .pt(px(28.0))
                    .pb(px(DSH_SPACE_32))
                    .child(header)
                    .child(notice_block(cx, palette, lang))
                    .child(range)
                    .child(body)
                    .child(footer_block(cx, palette, lang)),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：纯状态 + 本地最小 fake 数据源（不依赖真实网络或 GPUI 窗口）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context as TaskContext, Poll, Waker};

    use chiron_client::ClientError;

    use super::{
        BillingCopy, CustomRangeError, Lang, RangeProblem, USAGE_DAY_MS, USAGE_MONTH_MS,
        USAGE_WEEK_MS, UsageClock, UsageController, UsageDataSource, UsageFailure, UsagePhase,
        UsageQuery, UsageRange, UsageRequest, UsageSummary, UsageTotals, format_count,
        format_utc_datetime, range_echo_texts, status_text, sum_tokens, t,
    };

    type FakeAlias = VecDeque<Result<UsageSummary, ClientError>>;

    const NOW: i64 = 1_700_000_000_000;

    struct FakeUsageSource {
        responses: Mutex<FakeAlias>,
        requests: Mutex<Vec<UsageQuery>>,
    }

    impl FakeUsageSource {
        fn new(responses: Vec<Result<UsageSummary, ClientError>>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<UsageQuery> {
            self.requests.lock().expect("requests lock").clone()
        }
    }

    impl UsageDataSource for FakeUsageSource {
        fn fetch_usage(
            &self,
            query: UsageQuery,
        ) -> futures_util::future::LocalBoxFuture<'static, Result<UsageSummary, ClientError>>
        {
            self.requests.lock().expect("requests lock").push(query);
            let next = self
                .responses
                .lock()
                .expect("responses lock")
                .pop_front()
                .unwrap_or_else(|| Ok(UsageSummary::default()));
            Box::pin(async move { next })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = TaskContext::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn load(
        controller: &mut UsageController,
        source: &FakeUsageSource,
        request: UsageRequest,
    ) -> bool {
        block_on(controller.load(source, &request))
    }

    fn sample_summary(from: Option<i64>, to: Option<i64>) -> UsageSummary {
        UsageSummary {
            from,
            to,
            total: UsageTotals {
                turns: 7,
                input_tokens: 12_345,
                output_tokens: 6_789,
                turns_missing_tokens: 1,
            },
            days: vec![
                super::UsageDay {
                    date: "2023-11-13".to_owned(),
                    turns: 3,
                    input_tokens: 5_000,
                    output_tokens: 2_000,
                    turns_missing_tokens: 0,
                },
                super::UsageDay {
                    date: "2023-11-14".to_owned(),
                    turns: 4,
                    input_tokens: 7_345,
                    output_tokens: 4_789,
                    turns_missing_tokens: 1,
                },
            ],
            by_status: vec![
                super::UsageStatusBucket {
                    status: "completed".to_owned(),
                    turns: 6,
                    input_tokens: 12_000,
                    output_tokens: 6_500,
                    turns_missing_tokens: 0,
                },
                super::UsageStatusBucket {
                    status: "failed".to_owned(),
                    turns: 1,
                    input_tokens: 345,
                    output_tokens: 289,
                    turns_missing_tokens: 1,
                },
            ],
            by_model: vec![
                super::UsageModelBucket {
                    model: Some("chiron-test-model".to_owned()),
                    turns: 5,
                    input_tokens: 10_000,
                    output_tokens: 5_000,
                    turns_missing_tokens: 0,
                },
                super::UsageModelBucket {
                    model: None,
                    turns: 2,
                    input_tokens: 2_345,
                    output_tokens: 1_789,
                    turns_missing_tokens: 1,
                },
            ],
        }
    }

    fn empty_summary(from: Option<i64>, to: Option<i64>) -> UsageSummary {
        UsageSummary {
            from,
            to,
            ..UsageSummary::default()
        }
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some("test_error".to_owned()),
            message: Some("usage store unavailable".to_owned()),
        }
    }

    struct FixedClock(i64);

    impl UsageClock for FixedClock {
        fn now_ms(&self) -> Option<i64> {
            Some(self.0)
        }
    }

    #[test]
    fn clock_contract_and_initial_all_request() {
        // 可注入的时钟接口在测试里就是最小实现；默认 All 不需要任何墙钟。
        assert_eq!(FixedClock(NOW).now_ms(), Some(NOW));
        let fake = FakeUsageSource::new(vec![Ok(sample_summary(None, None))]);
        let mut controller = UsageController::new();
        assert_eq!(controller.phase(), &UsagePhase::Idle);
        let request = controller
            .initial_request(None)
            .expect("initial All request");
        assert_eq!(request.query(), UsageQuery::new());
        assert!(controller.phase().is_loading());
        // 初始加载在飞时再次触发/点“全部”不会重复请求。
        assert!(controller.initial_request(None).is_none());
        assert!(controller.select_range(UsageRange::All, None).is_none());
        assert!(load(&mut controller, &fake, request));
        assert!(matches!(
            controller.phase(),
            UsagePhase::Ready(summary) if summary.total.turns == 7
        ));
        assert_eq!(fake.requests(), vec![UsageQuery::new()]);
    }

    #[test]
    fn relative_ranges_send_real_bounds_and_apply_server_echo() {
        let fake = FakeUsageSource::new(vec![
            Ok(sample_summary(Some(NOW - USAGE_WEEK_MS), Some(NOW))),
            Ok(sample_summary(Some(NOW - USAGE_MONTH_MS), Some(NOW))),
        ]);
        let mut controller = UsageController::new();

        let week = controller
            .select_range(UsageRange::Last7Days, Some(NOW))
            .expect("7 day request");
        assert_eq!(controller.selected_range(), UsageRange::Last7Days);
        assert_eq!(
            week.query(),
            UsageQuery::new().from_ms(NOW - USAGE_WEEK_MS).to_ms(NOW)
        );
        assert!(load(&mut controller, &fake, week));
        match controller.phase() {
            UsagePhase::Ready(summary) => {
                assert_eq!(summary.from, Some(NOW - USAGE_WEEK_MS));
                assert_eq!(summary.to, Some(NOW));
            }
            other => panic!("expected ready, got {other:?}"),
        }

        let month = controller
            .select_range(UsageRange::Last30Days, Some(NOW))
            .expect("30 day request");
        assert_eq!(
            month.query(),
            UsageQuery::new().from_ms(NOW - USAGE_MONTH_MS).to_ms(NOW)
        );
        // 在飞时重复选择同一范围或重试不会重复发送。
        assert!(
            controller
                .select_range(UsageRange::Last30Days, Some(NOW))
                .is_none()
        );
        assert!(controller.retry(Some(NOW)).is_none());
        assert!(controller.refresh(Some(NOW)).is_none());
        assert!(load(&mut controller, &fake, month));
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn relative_refresh_recomputes_now_and_ready_same_range_is_deduped() {
        let later = NOW + 60_000;
        let fake = FakeUsageSource::new(vec![
            Ok(sample_summary(Some(NOW - USAGE_WEEK_MS), Some(NOW))),
            Ok(sample_summary(Some(later - USAGE_WEEK_MS), Some(later))),
        ]);
        let mut controller = UsageController::new();
        let first = controller
            .select_range(UsageRange::Last7Days, Some(NOW))
            .expect("first request");
        assert!(load(&mut controller, &fake, first));
        // 已成功且查询未变的同一筛选再次点击不会重复请求。
        assert!(
            controller
                .select_range(UsageRange::Last7Days, Some(NOW))
                .is_none()
        );
        assert_eq!(fake.requests().len(), 1);
        // 显式刷新会以当前时间重新计算并强制重发。
        let second = controller.refresh(Some(later)).expect("refresh request");
        assert_ne!(second.generation(), first.generation());
        assert_eq!(
            second.query(),
            UsageQuery::new()
                .from_ms(later - USAGE_WEEK_MS)
                .to_ms(later)
        );
        assert!(controller.phase().is_loading());
        assert!(load(&mut controller, &fake, second));
        assert_eq!(fake.requests().len(), 2);
        assert_eq!(fake.requests()[1].to, Some(later));
    }

    #[test]
    fn stale_or_duplicate_results_are_ignored() {
        let mut controller = UsageController::new();
        let old = controller.initial_request(None).expect("old request");
        let new = controller
            .select_range(UsageRange::Last7Days, Some(NOW))
            .expect("new request");
        // 旧请求先返回：被世代号拒绝，页面仍是 Loading，不会闪回旧数据。
        assert!(!controller.apply_result(&old, Ok(sample_summary(None, None))));
        assert!(controller.phase().is_loading());
        assert!(controller.apply_result(
            &new,
            Ok(sample_summary(Some(NOW - USAGE_WEEK_MS), Some(NOW)))
        ));
        // 重复投递同一个结果：忽略。
        assert!(!controller.apply_result(&new, Ok(sample_summary(None, None))));
        match controller.phase() {
            UsagePhase::Ready(summary) => assert_eq!(summary.from, Some(NOW - USAGE_WEEK_MS)),
            other => panic!("expected ready, got {other:?}"),
        }
    }

    #[test]
    fn empty_summary_is_ready_empty_not_failure() {
        let fake = FakeUsageSource::new(vec![Ok(empty_summary(Some(0), Some(0)))]);
        let mut controller = UsageController::new();
        controller.set_custom_from("0");
        controller.set_custom_to("0");
        let request = controller.apply_custom().expect("from == to is valid");
        assert_eq!(request.query(), UsageQuery::new().from_ms(0).to_ms(0));
        assert!(load(&mut controller, &fake, request));
        match controller.phase() {
            UsagePhase::Ready(summary) => {
                assert_eq!(summary.total.turns, 0);
                assert!(summary.days.is_empty());
                assert_eq!(summary.from, Some(0));
                assert_eq!(summary.to, Some(0));
            }
            other => panic!("expected ready empty, got {other:?}"),
        }
        assert!(controller.phase().is_empty());
        assert!(controller.phase().failure().is_none());
        assert_eq!(fake.requests(), vec![UsageQuery::new().from_ms(0).to_ms(0)]);
    }

    #[test]
    fn custom_bounds_parse_trim_and_send_exact_query() {
        let fake = FakeUsageSource::new(vec![
            Ok(sample_summary(
                Some(1_700_000_000_000),
                Some(1_700_086_400_000),
            )),
            Ok(sample_summary(None, None)),
        ]);
        let mut controller = UsageController::new();
        assert!(
            controller
                .select_range(UsageRange::Custom, Some(NOW))
                .is_none()
        );
        assert_eq!(controller.selected_range(), UsageRange::Custom);
        assert_eq!(controller.phase(), &UsagePhase::Idle);
        assert!(fake.requests().is_empty());

        controller.set_custom_from(" 1700000000000 ");
        controller.set_custom_to("1700086400000");
        let request = controller.apply_custom().expect("custom request");
        assert_eq!(
            request.query(),
            UsageQuery::new()
                .from_ms(1_700_000_000_000)
                .to_ms(1_700_086_400_000)
        );
        assert!(controller.phase().is_loading());
        assert!(load(&mut controller, &fake, request));
        match controller.phase() {
            UsagePhase::Ready(summary) => {
                assert_eq!(summary.from, Some(1_700_000_000_000));
                assert_eq!(summary.to, Some(1_700_086_400_000));
            }
            other => panic!("expected ready, got {other:?}"),
        }

        // 留空/空白 = 该侧不设限。
        controller.set_custom_from("   ");
        controller.set_custom_to("");
        let unbounded = controller.apply_custom().expect("unbounded request");
        assert_eq!(unbounded.query(), UsageQuery::new());
        assert!(load(&mut controller, &fake, unbounded));
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn invalid_custom_range_is_rejected_without_sending() {
        let mut controller = UsageController::new();
        let cases = [
            ("abc", "", CustomRangeError::FromInvalid),
            ("", "12x", CustomRangeError::ToInvalid),
            ("-1", "", CustomRangeError::NegativeFrom),
            ("", "-5", CustomRangeError::NegativeTo),
            ("10", "9", CustomRangeError::FromAfterTo),
        ];
        for (from, to, expected) in cases {
            controller.set_custom_from(from);
            controller.set_custom_to(to);
            assert!(controller.apply_custom().is_none(), "{from:?}/{to:?}");
            assert_eq!(
                controller.range_problem(),
                Some(RangeProblem::Invalid(expected)),
                "{from:?}/{to:?}"
            );
            assert_eq!(controller.phase(), &UsagePhase::Idle);
            assert!(!controller.is_in_flight());
        }
    }

    #[test]
    fn editing_custom_input_clears_previous_problem() {
        let mut controller = UsageController::new();
        controller.set_custom_from("-1");
        assert!(controller.apply_custom().is_none());
        assert_eq!(
            controller.range_problem(),
            Some(RangeProblem::Invalid(CustomRangeError::NegativeFrom))
        );
        controller.set_custom_from("9");
        assert_eq!(controller.range_problem(), None);
        controller.set_custom_from("9");
        controller.set_custom_to("2");
        assert!(controller.apply_custom().is_none());
        assert_eq!(
            controller.range_problem(),
            Some(RangeProblem::Invalid(CustomRangeError::FromAfterTo))
        );
        controller.set_custom_to("20");
        assert_eq!(controller.range_problem(), None);
        let request = controller.apply_custom().expect("valid after edit");
        assert_eq!(request.query(), UsageQuery::new().from_ms(9).to_ms(20));
    }

    #[test]
    fn missing_clock_blocks_relative_ranges_but_not_all_or_custom() {
        let mut controller = UsageController::new();
        assert!(
            controller
                .select_range(UsageRange::Last30Days, None)
                .is_none()
        );
        assert_eq!(
            controller.range_problem(),
            Some(RangeProblem::ClockUnavailable)
        );
        assert_eq!(controller.phase(), &UsagePhase::Idle);
        assert!(!controller.is_in_flight());

        // “全部”不需要时钟。
        let all = controller
            .select_range(UsageRange::All, None)
            .expect("All request");
        assert_eq!(all.query(), UsageQuery::new());
        // 自定义区间不需要时钟；不同查询可取代在飞请求。
        controller.set_custom_from("10");
        controller.set_custom_to("20");
        let custom = controller.apply_custom().expect("custom request");
        assert_eq!(custom.query(), UsageQuery::new().from_ms(10).to_ms(20));
        assert_eq!(controller.range_problem(), None);
    }

    #[test]
    fn http_500_is_failure_not_fake_zero() {
        let fake = FakeUsageSource::new(vec![Err(http_error(500))]);
        let mut controller = UsageController::new();
        let request = controller.initial_request(None).expect("request");
        assert!(load(&mut controller, &fake, request));
        assert_eq!(
            controller.phase(),
            &UsagePhase::Failed(UsageFailure::Http {
                status: 500,
                code: Some("test_error".to_owned()),
                message: Some("usage store unavailable".to_owned()),
            })
        );
        assert!(controller.phase().summary().is_none());
        assert!(!controller.phase().is_empty());
        assert!(!controller.phase().is_loading());
    }

    #[test]
    fn unauthorized_and_401_are_unauthenticated_failures() {
        let errors = [
            ClientError::Unauthenticated("session expired".to_owned()),
            ClientError::HttpStatus {
                status: 401,
                code: None,
                message: Some("sign in first".to_owned()),
            },
        ];
        for error in errors {
            let fake = FakeUsageSource::new(vec![Err(error.clone())]);
            let mut controller = UsageController::new();
            let request = controller.initial_request(None).expect("request");
            assert!(load(&mut controller, &fake, request));
            assert!(
                matches!(
                    controller.phase(),
                    UsagePhase::Failed(UsageFailure::Unauthenticated(_))
                ),
                "{error:?}"
            );
            assert!(controller.phase().summary().is_none());
        }
    }

    #[test]
    fn network_error_is_network_failure() {
        let fake = FakeUsageSource::new(vec![Err(ClientError::Transport {
            kind: chiron_client::TransportErrorKind::Timeout,
            message: "request timed out".to_owned(),
        })]);
        let mut controller = UsageController::new();
        let request = controller.initial_request(None).expect("request");
        assert!(load(&mut controller, &fake, request));
        assert_eq!(
            controller.phase(),
            &UsagePhase::Failed(UsageFailure::Network {
                kind: Some(chiron_client::TransportErrorKind::Timeout),
                message: "request timed out".to_owned(),
            })
        );
    }

    #[test]
    fn unsupported_invalid_config_and_too_large_are_truthful_failures() {
        let cases = [
            (
                ClientError::Unsupported("no usage endpoint".to_owned()),
                UsageFailure::Unsupported("no usage endpoint".to_owned()),
            ),
            (
                ClientError::InvalidResponse("bad payload".to_owned()),
                UsageFailure::InvalidResponse("bad payload".to_owned()),
            ),
            (
                ClientError::Config("missing client".to_owned()),
                UsageFailure::Config("missing client".to_owned()),
            ),
            (
                ClientError::ResponseTooLarge { limit: 1024 },
                UsageFailure::ResponseTooLarge { limit: 1024 },
            ),
        ];
        for (error, expected) in cases {
            let fake = FakeUsageSource::new(vec![Err(error)]);
            let mut controller = UsageController::new();
            let request = controller.initial_request(None).expect("request");
            assert!(load(&mut controller, &fake, request));
            assert_eq!(controller.phase(), &UsagePhase::Failed(expected));
        }
    }

    #[test]
    fn retry_after_failure_starts_new_generation_and_dedupes_in_flight() {
        let fake = FakeUsageSource::new(vec![Err(http_error(500)), Ok(sample_summary(None, None))]);
        let mut controller = UsageController::new();
        let first = controller.initial_request(None).expect("initial request");
        assert!(load(&mut controller, &fake, first));
        assert!(matches!(
            controller.phase(),
            UsagePhase::Failed(UsageFailure::Http { status: 500, .. })
        ));

        let retry = controller.retry(None).expect("retry request");
        assert!(retry.generation() > first.generation());
        assert_eq!(retry.query(), first.query());
        assert!(controller.phase().is_loading());
        // 在飞时重试/刷新/点同一筛选都不会重复发请求。
        assert!(controller.retry(None).is_none());
        assert!(controller.refresh(None).is_none());
        assert!(controller.select_range(UsageRange::All, None).is_none());
        assert_eq!(fake.requests().len(), 1, "no request sent before load");
        assert!(load(&mut controller, &fake, retry));
        assert!(matches!(
            controller.phase(),
            UsagePhase::Ready(summary) if summary.total.turns == 7
        ));
        assert_eq!(fake.requests().len(), 2);
        // 旧失败请求的迟到结果不会覆盖成功结果。
        assert!(!controller.apply_result(&first, Err(http_error(500))));
        assert!(matches!(controller.phase(), UsagePhase::Ready(_)));
    }

    #[test]
    fn failure_then_switch_range_clears_old_failure_and_loads_new_query() {
        let fake = FakeUsageSource::new(vec![
            Err(http_error(500)),
            Ok(empty_summary(Some(NOW - USAGE_WEEK_MS), Some(NOW))),
        ]);
        let mut controller = UsageController::new();
        let first = controller.initial_request(None).expect("initial request");
        assert!(load(&mut controller, &fake, first));
        assert!(controller.phase().failure().is_some());
        let next = controller
            .select_range(UsageRange::Last7Days, Some(NOW))
            .expect("switch range request");
        assert!(controller.phase().is_loading());
        assert!(load(&mut controller, &fake, next));
        assert!(controller.phase().is_empty());
        assert!(controller.phase().failure().is_none());
        assert_eq!(
            fake.requests()[1],
            UsageQuery::new().from_ms(NOW - USAGE_WEEK_MS).to_ms(NOW)
        );
    }

    #[test]
    fn count_formatting_is_exact_and_overflow_safe() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(7), "7");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(12_345), "12,345");
        assert_eq!(format_count(1_234_567_890), "1,234,567,890");
        assert_eq!(
            format_count(u128::from(u64::MAX)),
            "18,446,744,073,709,551,615"
        );
        assert_eq!(
            sum_tokens(u64::MAX, u64::MAX),
            36_893_488_147_419_103_230_u128
        );
        assert_eq!(
            format_count(sum_tokens(u64::MAX, u64::MAX)),
            "36,893,488,147,419,103,230"
        );
    }

    #[test]
    fn utc_datetime_formatting_is_correct() {
        assert_eq!(format_utc_datetime(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_utc_datetime(1_700_000_000_000),
            "2023-11-14 22:13:20 UTC"
        );
        assert_eq!(
            format_utc_datetime(86_400_000 + 3_661_000),
            "1970-01-02 01:01:01 UTC"
        );
        assert_eq!(format_utc_datetime(-1), "1969-12-31 23:59:59 UTC");
        assert_eq!(format_utc_datetime(USAGE_DAY_MS), "1970-01-02 00:00:00 UTC");
    }

    #[test]
    fn range_echo_texts_distinguish_unbounded_and_concrete_bounds() {
        let (human, exact) = range_echo_texts(Lang::EnUs, None, None);
        assert_eq!(human, "All time");
        assert_eq!(exact, "Unix ms: from unbounded · to unbounded");

        let (human, exact) = range_echo_texts(Lang::EnUs, Some(0), Some(86_400_000));
        assert_eq!(human, "1970-01-01 00:00:00 UTC → 1970-01-02 00:00:00 UTC");
        assert_eq!(exact, "Unix ms: from 0 · to 86,400,000");

        let (human, exact) = range_echo_texts(Lang::EnUs, Some(1_700_000_000_000), None);
        assert_eq!(human, "2023-11-14 22:13:20 UTC → no upper bound");
        assert_eq!(exact, "Unix ms: from 1,700,000,000,000 · to unbounded");

        let (human, exact) = range_echo_texts(Lang::ZhCn, None, Some(0));
        assert_eq!(human, "不设下限 → 1970-01-01 00:00:00 UTC");
        assert_eq!(exact, "Unix ms：from 不限 · to 0");
    }

    #[test]
    fn status_labels_are_localized_and_unknown_status_is_raw() {
        assert_eq!(status_text(Lang::EnUs, "running"), "Running");
        assert_eq!(status_text(Lang::EnUs, "completed"), "Completed");
        assert_eq!(status_text(Lang::EnUs, "failed"), "Failed");
        assert_eq!(status_text(Lang::EnUs, "cancelled"), "Cancelled");
        assert_eq!(status_text(Lang::EnUs, "queued"), "queued");
        assert_eq!(status_text(Lang::ZhCn, "completed"), "已完成");
        assert_eq!(status_text(Lang::Ar, "failed"), "فشل");
    }

    #[test]
    fn copy_table_is_complete_in_three_languages_and_keeps_placeholders() {
        for key in BillingCopy::ALL {
            for lang in Lang::ALL {
                assert!(
                    !t(*lang, *key).trim().is_empty(),
                    "empty copy for {key:?} in {lang:?}"
                );
            }
        }
        for lang in Lang::ALL {
            assert!(t(*lang, BillingCopy::ErrorHttpBody).contains("{status}"));
            for key in [
                BillingCopy::MissingWarning,
                BillingCopy::TurnsCount,
                BillingCopy::DailyTotal,
                BillingCopy::InOut,
                BillingCopy::MissingShort,
                BillingCopy::RangeExact,
            ] {
                assert!(
                    t(*lang, key).contains('{'),
                    "placeholder missing in {key:?}"
                );
            }
        }
        // 至少确认三种语言不是复制粘贴同一份文案。
        assert_ne!(
            t(Lang::ZhCn, BillingCopy::Title),
            t(Lang::EnUs, BillingCopy::Title)
        );
        assert_ne!(
            t(Lang::EnUs, BillingCopy::Title),
            t(Lang::Ar, BillingCopy::Title)
        );
    }
}
