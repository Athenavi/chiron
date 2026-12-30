//! 共享 DTO（gateway / store / 前端共用）。
//!
//! 字段对齐旧 Go API 与 `frontend-vue/src/api/**/*.ts` 的命名：整体
//! `rename_all = "camelCase"`，但旧 `UserResponse` 的 `password_set` /
//! `must_change_password` / `tenant_id` 用显式 `rename` 保持 snake_case，
//! 并额外接受 camelCase 作为 `alias`（前端 `AuthUser` 用的是 camelCase 形态）。
//!
//! 所有字段都带 `#[serde(default)]`，因此：
//!
//! - 请求体允许只给部分字段（本地免口令模式直接 `POST /v1/auth/session` 空 JSON 对象）；
//! - 响应体缺字段时解析成默认值而不是报错（旧后端与新网关并存期间更宽容）。

use serde::{Deserialize, Serialize};

/// `AuthSessionRequest::mode` 的本地免口令取值（对齐 `POST /v1/auth/session`）。
pub const AUTH_MODE_LOCAL: &str = "local";
/// `AuthSessionRequest::mode` 的单密码登录取值。
pub const AUTH_MODE_PASSWORD: &str = "password";
/// Maximum UTF-8 byte length of one session message body.
///
/// Mirrors the gateway's `MESSAGE_CONTENT_MAX_BYTES`; the gateway remains the authority.
pub const MESSAGE_CONTENT_MAX_BYTES: usize = 48 * 1024;

/// 登录 / 建会话请求体。
///
/// - 本地模式（`POST /v1/auth/session`，仅回环地址）：整条为空或 `{"mode":"local"}`，
///   `password` 与 `email` 都不需要，由桌面壳注入的 device token 兜底；
/// - 单密码模式（`POST /v1/auth/login`）：给 `email` + `password`，或只给 `password`
///   （本地单用户部署，服务端按 owner 绑定）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionRequest {
    /// 登录邮箱；本地单用户模式下可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// 密码；本地免口令模式可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// 会话模式：`local` / `password`，缺省由服务端推断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl AuthSessionRequest {
    /// 本地免口令模式请求体：只有 `mode = "local"`。
    pub fn local() -> Self {
        Self {
            mode: Some(AUTH_MODE_LOCAL.to_string()),
            ..Self::default()
        }
    }

    /// 单密码模式请求体（`email` 可空）。
    pub fn password(email: Option<&str>, password: &str) -> Self {
        Self {
            email: email.map(str::to_string),
            password: Some(password.to_string()),
            mode: Some(AUTH_MODE_PASSWORD.to_string()),
        }
    }
}

/// 会话里的用户信息，对齐旧 `api.UserResponse` 与前端 `AuthUser`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthUser {
    /// 用户 id。
    #[serde(default)]
    pub id: String,
    /// 登录邮箱。
    #[serde(default)]
    pub email: String,
    /// 展示名（旧 `name` / `nickname` 二者取一，缺省回退到邮箱）。
    #[serde(default)]
    pub name: String,
    /// 角色（`owner` / `admin` / `member` 等）。
    #[serde(default)]
    pub role: String,
    /// 昵称，旧接口里是可选的补充字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    /// 登录名，旧接口单独给出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// 租户 id（前端 `AuthUser.tenant_id`）。
    #[serde(
        default,
        rename = "tenant_id",
        alias = "tenantId",
        skip_serializing_if = "Option::is_none"
    )]
    pub tenant_id: Option<u64>,
    /// 是否已设置密码；**缺省语义是 `true`**（前端 `normalizeAuthUser` 只在显式为
    /// `false` 时才认为需要引导设置密码），因此这里用 `Option` 保留「字段缺失」。
    #[serde(default, rename = "password_set", alias = "passwordSet")]
    pub password_set: Option<bool>,
    /// 是否必须改密；同样保留「缺失」语义（缺省视为 `true`）。
    #[serde(default, rename = "must_change_password", alias = "mustChangePassword")]
    pub must_change_password: Option<bool>,
}

/// 建会话响应体：`{ "token": "...", "user": { ... } }`。
///
/// 与旧 `POST /v1/auth/session` 的 response 一致；token 同时会以 httpOnly cookie
/// （`SameSite=Lax`、`Path=/`）下发，浏览器端可只用 cookie。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionResponse {
    /// 会话令牌（Bearer / cookie 双通道）。
    #[serde(default)]
    pub token: String,
    /// 会话用户。
    #[serde(default)]
    pub user: AuthUser,
}

/// 会话列表项，字段对齐 `chiron-store` 的 `sessions` 表（`model::Session`）。
///
/// 时间戳是 Unix 毫秒（与 store 的 `now_ms()` 一致）；`archived` 不在列表投影里。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    /// 会话 id。
    #[serde(default)]
    pub id: String,
    /// 标题。
    #[serde(default)]
    pub title: String,
    /// 绑定的模型；未指定时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 创建时间（Unix 毫秒）。
    #[serde(default)]
    pub created_at: i64,
    /// 最后更新时间（Unix 毫秒）。
    #[serde(default)]
    pub updated_at: i64,
}

/// 会话列表响应。
///
/// 分页沿用 store 的 `limit`/`offset`：`total` 需要额外一次 COUNT，服务端不计数时
/// 省略；`next_cursor` 留给游标式分页的调用方，同样是可选字段。两者都缺失时解析
/// 出来的是 `None`，不会报错。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListResponse {
    /// 当前页的会话。
    #[serde(default)]
    pub sessions: Vec<SessionSummary>,
    /// 会话总数（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// 下一页游标（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

impl SessionListResponse {
    /// 只带当前页、不带分页元信息的响应。
    pub fn new(sessions: Vec<SessionSummary>) -> Self {
        Self {
            sessions,
            ..Self::default()
        }
    }

    /// 带上总数的响应。
    pub fn with_total(mut self, total: u64) -> Self {
        self.total = Some(total);
        self
    }

    /// 带上下一页游标的响应。
    pub fn with_next_cursor(mut self, cursor: &str) -> Self {
        self.next_cursor = Some(cursor.to_string());
        self
    }
}

/// 建会话请求体：`title` 缺省为空串（由网关填默认标题），`model` 可空。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    /// 会话标题，空串表示由服务端生成。
    #[serde(default)]
    pub title: String,
    /// 绑定的模型，`None` 表示用默认模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl CreateSessionRequest {
    /// 只给标题的请求。
    pub fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            model: None,
        }
    }

    /// 追加模型选择。
    pub fn with_model(mut self, model: &str) -> Self {
        self.model = Some(model.to_string());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_session_response_round_trips_in_legacy_shape() {
        let response = AuthSessionResponse {
            token: "jwt-token".to_string(),
            user: AuthUser {
                id: "u1".to_string(),
                email: "owner@local".to_string(),
                name: "Owner".to_string(),
                role: "owner".to_string(),
                nickname: Some("主账号".to_string()),
                username: None,
                tenant_id: Some(1),
                password_set: Some(false),
                must_change_password: Some(false),
            },
        };
        let json = serde_json::to_value(&response).expect("serialize");
        assert_eq!(json["token"].as_str(), Some("jwt-token"));
        assert_eq!(json["user"]["id"].as_str(), Some("u1"));
        assert_eq!(json["user"]["email"].as_str(), Some("owner@local"));
        assert_eq!(json["user"]["name"].as_str(), Some("Owner"));
        assert_eq!(json["user"]["role"].as_str(), Some("owner"));
        assert_eq!(json["user"]["tenant_id"].as_u64(), Some(1));
        assert_eq!(json["user"]["password_set"].as_bool(), Some(false));
        assert_eq!(json["user"]["must_change_password"].as_bool(), Some(false));
        assert!(json["user"].get("username").is_none());
        assert!(json["user"].get("createdAt").is_none());

        let back: AuthSessionResponse = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, response);
    }

    #[test]
    fn auth_user_accepts_absent_and_camel_case_flags() {
        // 旧后端缺 password_set / must_change_password 时不能报错：缺省语义为 true。
        let bare: AuthUser =
            serde_json::from_str(r#"{"id":"u1","email":"a@b.c","name":"A","role":"member"}"#)
                .expect("bare user");
        assert_eq!(bare.password_set, None);
        assert_eq!(bare.must_change_password, None);

        // 前端 AuthUser 的 camelCase 形态同样能解析。
        let camel: AuthUser = serde_json::from_str(
            r#"{"id":"u2","email":"c@d.e","name":"C","role":"admin","tenantId":7,
                "passwordSet":true,"mustChangePassword":false}"#,
        )
        .expect("camel user");
        assert_eq!(camel.tenant_id, Some(7));
        assert_eq!(camel.password_set, Some(true));
        assert_eq!(camel.must_change_password, Some(false));
    }

    #[test]
    fn auth_session_request_tolerates_minimal_payloads() {
        // 本地免口令模式：空 JSON 对象即可。
        let empty: AuthSessionRequest = serde_json::from_str("{}").expect("local bootstrap body");
        assert_eq!(empty, AuthSessionRequest::default());

        let local = AuthSessionRequest::local();
        let json = serde_json::to_value(&local).expect("serialize");
        assert_eq!(json["mode"].as_str(), Some(AUTH_MODE_LOCAL));
        assert!(json.get("email").is_none());
        assert!(json.get("password").is_none());

        let login: AuthSessionRequest =
            serde_json::from_str(r#"{"email":"a@b.c","password":"pw"}"#).expect("login body");
        assert_eq!(login.email.as_deref(), Some("a@b.c"));
        assert_eq!(login.password.as_deref(), Some("pw"));
        assert_eq!(login.mode, None);

        let single_password = AuthSessionRequest::password(None, "pw");
        let json = serde_json::to_value(&single_password).expect("serialize");
        assert_eq!(json["password"].as_str(), Some("pw"));
        assert_eq!(json["mode"].as_str(), Some(AUTH_MODE_PASSWORD));
    }

    #[test]
    fn session_summary_round_trips_in_camel_case() {
        let summary = SessionSummary {
            id: "s1".to_string(),
            title: "新会话".to_string(),
            model: Some("gpt-5".to_string()),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_001_000,
        };
        let json = serde_json::to_value(&summary).expect("serialize");
        assert_eq!(json["createdAt"].as_i64(), Some(1_700_000_000_000));
        assert_eq!(json["updatedAt"].as_i64(), Some(1_700_000_001_000));
        assert!(json.get("created_at").is_none());
        let back: SessionSummary = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, summary);

        // 缺少时间戳/模型时按默认值解析，不报错。
        let bare: SessionSummary =
            serde_json::from_str(r#"{"id":"s2","title":"t"}"#).expect("bare");
        assert_eq!(bare.model, None);
        assert_eq!(bare.created_at, 0);
        assert_eq!(bare.updated_at, 0);
    }

    #[test]
    fn session_list_response_defaults_and_round_trips() {
        let list: SessionListResponse =
            serde_json::from_str(r#"{"sessions":[{"id":"s1","title":"t"}]}"#).expect("list");
        assert_eq!(list.sessions.len(), 1);
        assert_eq!(list.total, None);
        assert_eq!(list.next_cursor, None);

        let page = SessionListResponse::new(vec![SessionSummary::default()])
            .with_total(3)
            .with_next_cursor("cursor-2");
        let json = serde_json::to_value(&page).expect("serialize");
        assert_eq!(json["total"].as_u64(), Some(3));
        assert_eq!(json["nextCursor"].as_str(), Some("cursor-2"));
        assert!(json.get("next_cursor").is_none());
        assert_eq!(json["sessions"].as_array().map(Vec::len), Some(1));
        let back: SessionListResponse = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, page);
    }

    #[test]
    fn create_session_request_round_trips() {
        let empty: CreateSessionRequest = serde_json::from_str("{}").expect("empty body");
        assert_eq!(empty.title, "");
        assert_eq!(empty.model, None);

        let request = CreateSessionRequest::new("新会话").with_model("claude-x");
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["title"].as_str(), Some("新会话"));
        assert_eq!(json["model"].as_str(), Some("claude-x"));
        let back: CreateSessionRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, request);
    }
}
