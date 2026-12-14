#!/usr/bin/env python3
"""team_smoke.run_suite 的离线自测：假网关，不碰真机。

`run_suite()` 的 HTTP 客户端由 `client_factory` 注入。让**生产代码路径**
（登录 → 建号 → 首登改密 → SSE → 分享 → 邀请 → 重置/禁用/强制下线 → 清理）
整条跑一遍，只是把网线拔了。重点验证：

* 判据两侧都有反例（FAIL 与 PASS）；
* **SKIP 不是 PASS**：没有消息时分享页必须 SKIP；页面非 HTML 在非 strict 下 SKIP、
  strict 下 FAIL；
* 一次性密码、邀请令牌、分享令牌都不出现在报告里（报告只留布尔值与计数）；
* 失败也会清理测试账号，不在真实主机上攒垃圾。

跑法：

    python -m unittest discover -s scripts/tests -p 'test_*.py' -v
    python scripts/tests/test_team_smoke.py
"""

from __future__ import annotations

import io
import json
import re
import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS_DIR))

import team_smoke  # noqa: E402

OWNER_EMAIL = "owner@example.com"
OWNER_PASSWORD = "owner-pw"


class FakeState:
    def __init__(self) -> None:
        self.users: dict[str, dict] = {}
        self.sessions: dict[str, dict] = {}
        self.conversations: dict[str, dict] = {}
        self.shares: dict[str, dict] = {}
        self.invites: dict[str, dict] = {}
        self._seq = 0

    def new_id(self, prefix: str) -> str:
        self._seq += 1
        return f"{prefix}-{self._seq}"

    def add_user(self, *, email: str, username: str, password: str, role: str = "user", must_change: bool = True):
        user = {
            "id": self.new_id("user"),
            "email": email,
            "username": username,
            "password": password,
            "role": role,
            "must_change": must_change,
            "status": "active",
            "deleted": False,
        }
        self.users[user["id"]] = user
        return user

    def invalidate(self, user_id: str) -> None:
        for session in self.sessions.values():
            if session["user_id"] == user_id:
                session["valid"] = False

    def active_users(self) -> list[dict]:
        return [u for u in self.users.values() if not u["deleted"]]


def make_state() -> FakeState:
    state = FakeState()
    state.add_user(
        email=OWNER_EMAIL, username="owner", password=OWNER_PASSWORD, role="owner", must_change=False
    )
    return state


def _public(user: dict) -> dict:
    return {
        "id": user["id"],
        "email": user["email"],
        "username": user["username"],
        "role": user["role"],
        "must_change_password": user["must_change"],
    }


class FakeClient:
    """按路径路由的最小团队网关；未注册路径回 404。"""

    def __init__(self, state: FakeState, base: str, *, page_status: int = 200) -> None:
        self.state = state
        self.base = base
        self.token = ""
        self.page_status = page_status

    def _user(self):
        session = self.state.sessions.get(self.token)
        if not session or not session["valid"]:
            return None
        user = self.state.users.get(session["user_id"])
        if not user or user["deleted"] or user["status"] != "active":
            return None
        return user

    def _authed(self, allow_must_change: bool = False):
        user = self._user()
        if user is None:
            return None, (401, {"success": False})
        if user["must_change"] and not allow_must_change:
            return None, (403, {"success": False})
        return user, None

    def call(self, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        body = body or {}
        path = path.split("?", 1)[0]

        if method == "POST" and path == "/v1/auth/login":
            ident = body.get("email") or body.get("identifier") or ""
            user = next(
                (
                    u
                    for u in self.state.users.values()
                    if not u["deleted"] and (u["email"] == ident or u["username"] == ident)
                ),
                None,
            )
            if not user or user["status"] != "active" or user["password"] != body.get("password"):
                return 401, {"success": False, "error": "invalid credentials"}
            token = self.state.new_id("sess")
            self.state.sessions[token] = {"user_id": user["id"], "valid": True}
            self.token = token
            return 200, {"success": True, "data": {"user": _public(user)}}

        if method == "GET" and path == "/v1/admin/users":
            if self._user() is None:
                return 401, {"success": False}
            return 200, {"success": True, "data": {"users": [_public(u) for u in self.state.users.values()]}}

        if method == "POST" and path == "/v1/admin/users":
            if self._user() is None:
                return 401, {"success": False}
            user = self.state.add_user(
                email=body.get("email", ""),
                username=body.get("username", ""),
                password=f"Init!{len(self.state.users)}Aa1",
                role=body.get("role", "user"),
            )
            return 201, {
                "success": True,
                "data": {"user": _public(user), "initial_password": user["password"]},
            }

        if method == "POST" and path == "/v1/auth/password":
            user = self._user()
            if user is None:
                return 401, {"success": False}
            if user["password"] != body.get("old_password"):
                return 400, {"success": False}
            user["password"] = body.get("new_password", "")
            user["must_change"] = False
            return 200, {"success": True}

        if method == "GET" and path == "/v1/conversations":
            _, err = self._authed()
            return err or (200, {"success": True, "data": {"conversations": []}})

        if method == "POST" and path == "/v1/conversations":
            user, err = self._authed()
            if err:
                return err
            sid = self.state.new_id("conv")
            self.state.conversations[sid] = {"id": sid, "owner": user["id"], "messages": []}
            return 200, {"success": True, "data": {"id": sid}}

        match = re.fullmatch(r"/v1/conversations/([^/]+)", path)
        if match and method == "GET":
            user, err = self._authed()
            if err:
                return err
            conv = self.state.conversations.get(match.group(1))
            if not conv or conv["owner"] != user["id"]:
                return 404, {"success": False}
            return 200, {"success": True, "data": {"id": conv["id"], "messages": conv["messages"]}}

        if match and method == "DELETE":
            user, err = self._authed()
            if err:
                return err
            self.state.conversations.pop(match.group(1), None)
            for share in self.state.shares.values():
                if share["sid"] == match.group(1):
                    share["revoked"] = True
            return 200, {"success": True}

        if method == "POST" and path == "/v1/agent/submit":
            user, err = self._authed()
            if err:
                return err
            conv = self.state.conversations.get(body.get("session_id", ""))
            if not conv or conv["owner"] != user["id"]:
                return 404, {"success": False}
            conv["messages"].extend(
                [
                    {"id": self.state.new_id("msg"), "role": "user", "content": "ping"},
                    {"id": self.state.new_id("msg"), "role": "assistant", "content": "pong"},
                ]
            )
            return 202, {"success": True}

        match = re.fullmatch(r"/v1/conversations/([^/]+)/share", path)
        if match and method == "POST":
            user, err = self._authed()
            if err:
                return err
            conv = self.state.conversations.get(match.group(1))
            if not conv or conv["owner"] != user["id"]:
                return 404, {"success": False}
            if not body.get("message_ids"):
                return 400, {"success": False}
            token = self.state.new_id("share")
            self.state.shares[token] = {"sid": conv["id"], "revoked": False}
            return 200, {
                "success": True,
                "data": {"share_id": token, "url": f"https://fake/s/{token}", "has_password": False},
            }

        if match and method == "DELETE":
            user, err = self._authed()
            if err:
                return err
            for share in self.state.shares.values():
                if share["sid"] == match.group(1):
                    share["revoked"] = True
            return 200, {"success": True}

        match = re.fullmatch(r"/v1/share/([^/]+)", path)
        if match and method == "GET":
            share = self.state.shares.get(match.group(1))
            if not share:
                return 404, {"success": False}
            if share["revoked"]:
                return 410, {"success": False, "code": "share_revoked"}
            conv = self.state.conversations.get(share["sid"])
            messages = [m for m in (conv or {}).get("messages", []) if m["role"] in ("user", "assistant")]
            return 200, {"success": True, "data": {"id": share["sid"], "messages": messages}}

        match = re.fullmatch(r"/v1/admin/users/([^/]+)/invite", path)
        if match and method == "POST":
            if self._user() is None:
                return 401, {"success": False}
            token = self.state.new_id("inv")
            self.state.invites[token] = {"user_id": match.group(1), "used": False}
            return 200, {
                "success": True,
                "data": {"token": token, "invite_url": f"https://fake/invite?token={token}"},
            }

        if method == "POST" and path == "/v1/auth/invite/accept":
            invite = self.state.invites.get(body.get("token", ""))
            if not invite or invite["used"]:
                return 400, {"success": False}
            invite["used"] = True
            invitee = self.state.users.get(invite["user_id"])
            if invitee:
                invitee["password"] = body.get("password", "")
                invitee["must_change"] = False
            return 200, {"success": True}

        match = re.fullmatch(r"/v1/admin/users/([^/]+)", path)
        if match and method == "DELETE":
            if self._user() is None:
                return 401, {"success": False}
            target = self.state.users.get(match.group(1))
            if target:
                target["deleted"] = True
                self.state.invalidate(target["id"])
            return 200, {"success": True}

        match = re.fullmatch(r"/v1/admin/users/([^/]+)/password/reset", path)
        if match and method == "POST":
            if self._user() is None:
                return 401, {"success": False}
            target = self.state.users.get(match.group(1))
            if not target:
                return 404, {"success": False}
            target["password"] = f"Reset!{target['id']}Aa1"
            target["must_change"] = True
            self.state.invalidate(target["id"])
            return 200, {"success": True, "data": {"temporary_password": target["password"]}}

        match = re.fullmatch(r"/v1/admin/users/([^/]+)/(disable|enable|force-logout)", path)
        if match and method == "POST":
            if self._user() is None:
                return 401, {"success": False}
            target = self.state.users.get(match.group(1))
            if not target:
                return 404, {"success": False}
            action = match.group(2)
            if action == "disable":
                target["status"] = "disabled"
                self.state.invalidate(target["id"])
            elif action == "enable":
                target["status"] = "active"
            else:
                self.state.invalidate(target["id"])
            return 200, {"success": True}

        return 404, {"success": False}

    def fetch_text(self, path: str, accept: str = "text/html") -> tuple[int, str, str]:
        match = re.fullmatch(r"/s/([^/]+)", path.split("?", 1)[0])
        if not match:
            return 404, "", ""
        if self.page_status != 200:
            return self.page_status, "", ""
        if match.group(1) not in self.state.shares:
            return 404, "", ""
        return 200, "text/html; charset=utf-8", "<!doctype html><html></html>"

    def open_stream(self, path: str, timeout: float):
        return io.BytesIO(
            b'data: {"type":"text","content":"pong"}\n\n'
            b'data: {"type":"turn_done"}\n\n'
        )


def factory(state: FakeState, *, page_status: int = 200):
    return lambda base: FakeClient(state, base, page_status=page_status)


def run_suite_with(state: FakeState, **kwargs) -> dict:
    options = {
        "sse": True,
        "strict_web": True,
        "client_factory": factory(state),
        "log": lambda _msg: None,
    }
    options.update(kwargs)
    return team_smoke.run_suite("https://fake.example", OWNER_EMAIL, OWNER_PASSWORD, **options)


def step_status(report: dict) -> dict[str, str]:
    return {step["name"]: step["status"] for step in report["steps"]}


class TestTeamSmokeHappyPath(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.state = make_state()
        cls.report = run_suite_with(cls.state)
        cls.status = step_status(cls.report)

    def test_suite_passes(self):
        self.assertTrue(self.report["ok"], self.report["steps"])

    def test_covers_required_flows(self):
        for name in (
            "owner 登录",
            "首登标记 must_change_password",
            "未改密访问业务接口被拦",
            "首次改密",
            "SSE 首 token 到达",
            "SSE 回合完成",
            "创建分享链接",
            "匿名读取分享内容",
            "匿名分享页 HTML 可访问",
            "撤销后匿名访问返回 410",
            "生成一次性邀请",
            "受邀人设置密码",
            "强制下线",
            "强制下线后旧会话失效",
        ):
            self.assertEqual(self.status.get(name), "PASS", f"{name} 未通过：{self.status}")

    def test_sse_metrics_recorded(self):
        self.assertIsNotNone(self.report["metrics"]["sse_first_token_ms"])
        self.assertGreater(self.report["metrics"]["share_messages"], 0)

    def test_share_link_revoked_after_suite(self):
        self.assertTrue(self.state.shares, "应创建过分享")
        self.assertTrue(all(share["revoked"] for share in self.state.shares.values()))

    def test_temporary_accounts_cleaned_up(self):
        leftovers = [u["email"] for u in self.state.active_users() if u["role"] != "owner"]
        self.assertEqual(leftovers, [])

    def test_no_secrets_in_report(self):
        blob = json.dumps(self.report, ensure_ascii=False)
        for secret in ("Init!", "Reset!", "Invite!", "Smoke!", "share-", "inv-"):
            self.assertNotIn(secret, blob, f"报告泄漏了 {secret}")
        self.assertNotIn(OWNER_PASSWORD, blob)


class TestTeamSmokeSkipsAndFailures(unittest.TestCase):
    def test_share_is_skip_without_messages(self):
        state = make_state()
        report = run_suite_with(state, sse=False)
        status = step_status(report)
        self.assertTrue(report["ok"], report["steps"])
        self.assertEqual(status.get("匿名分享页"), "SKIP")
        self.assertIsNone(report["metrics"]["share_messages"])
        self.assertEqual(state.shares, {}, "没有消息时不应创建分享")

    def test_page_not_html_is_skip_when_not_strict(self):
        state = make_state()
        report = run_suite_with(state, strict_web=False, client_factory=factory(state, page_status=404))
        self.assertTrue(report["ok"], report["steps"])
        self.assertEqual(step_status(report).get("匿名分享页 HTML 可访问"), "SKIP")

    def test_page_not_html_fails_when_strict(self):
        state = make_state()
        report = run_suite_with(state, strict_web=True, client_factory=factory(state, page_status=404))
        self.assertFalse(report["ok"])
        self.assertEqual(report["failed_step"], "匿名分享页 HTML 可访问")
        self.assertTrue(all(share["revoked"] for share in state.shares.values()))

    def test_bad_owner_password_fails_login(self):
        state = make_state()
        report = team_smoke.run_suite(
            "https://fake.example",
            OWNER_EMAIL,
            "wrong-password",
            sse=False,
            client_factory=factory(state),
            log=lambda _msg: None,
        )
        self.assertFalse(report["ok"])
        self.assertEqual(report["failed_step"], "owner 登录")


if __name__ == "__main__":
    unittest.main()
