"""受控 PR 外呼：目标校验、provider URL/请求体、SSRF POST 的边界。"""

from __future__ import annotations

import httpx
import pytest
from fastapi import HTTPException

from app.api import internal_git as ig
from app.tools import ssrf


def _req(provider="github", **overrides):
    data = {
        "provider": provider,
        "host": "github.com" if provider == "github" else "gitlab.com",
        "path": "acme/repo",
        "title": "Add feature",
        "body": "Body",
        "base": "main",
        "head": "feature/x",
        "token": "secret-token",
    }
    data.update(overrides)
    return ig.PullRequestRequest(**data)


def test_validate_target_rejects_self_hosted():
    assert ig._validate_target("github", "github.com") == "https://api.github.com"
    assert ig._validate_target("gitlab", "gitlab.com") == "https://gitlab.com"
    with pytest.raises(HTTPException):
        ig._validate_target("github", "git.example.com")
    with pytest.raises(HTTPException):
        ig._validate_target("bitbucket", "bitbucket.org")


def test_validate_repo_path_rejects_traversal():
    assert ig._validate_repo_path("group/sub/repo") == "group/sub/repo"
    for bad in ("", "/../x", "a/../../b", "a b/c", "a//b"):
        with pytest.raises(HTTPException):
            ig._validate_repo_path(bad)


class _DummyClient:
    async def __aenter__(self):
        return self

    async def __aexit__(self, *_exc):
        return False


@pytest.mark.asyncio
async def test_create_github_builds_expected_request(monkeypatch):
    captured: dict[str, object] = {}

    async def fake_post(client, url, *, json_body, headers=None, **kwargs):
        captured.update(url=url, body=json_body, headers=headers)
        return httpx.Response(201, json={"number": 7, "html_url": "https://github.com/acme/repo/pull/7", "state": "open"})

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "post_json_safe", fake_post)

    out = await ig._create_github("https://api.github.com", "acme/repo", _req())
    assert out == {"number": 7, "url": "https://github.com/acme/repo/pull/7", "state": "open"}
    assert captured["url"] == "https://api.github.com/repos/acme/repo/pulls"
    assert captured["body"] == {"title": "Add feature", "body": "Body", "head": "feature/x", "base": "main"}
    assert captured["headers"]["Authorization"] == "Bearer secret-token"


@pytest.mark.asyncio
async def test_create_gitlab_uses_encoded_project_and_private_token(monkeypatch):
    captured: dict[str, object] = {}

    async def fake_post(client, url, *, json_body, headers=None, **kwargs):
        captured.update(url=url, body=json_body, headers=headers)
        return httpx.Response(201, json={"iid": 3, "web_url": "https://gitlab.com/group/sub/repo/-/merge_requests/3", "state": "opened"})

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "post_json_safe", fake_post)

    out = await ig._create_gitlab(
        "https://gitlab.com",
        "group/sub/repo",
        _req("gitlab", path="group/sub/repo"),
    )
    assert out["number"] == 3
    assert captured["url"] == "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/merge_requests"
    assert captured["headers"]["PRIVATE-TOKEN"] == "secret-token"
    assert captured["body"]["source_branch"] == "feature/x"
    assert captured["body"]["target_branch"] == "main"


@pytest.mark.asyncio
async def test_provider_error_redacts_token(monkeypatch):
    async def fake_post(client, url, *, json_body, headers=None, **kwargs):
        return httpx.Response(401, text="bad token secret-token")

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "post_json_safe", fake_post)

    with pytest.raises(HTTPException) as exc:
        await ig._create_github("https://api.github.com", "acme/repo", _req())
    assert exc.value.status_code == 502
    assert "secret-token" not in str(exc.value.detail)


@pytest.mark.asyncio
async def test_post_json_safe_rejects_redirect(monkeypatch):
    monkeypatch.setattr(ssrf, "assert_safe_url", lambda _url: None)

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(302, headers={"location": "https://evil.example/"})

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler), follow_redirects=False)
    try:
        with pytest.raises(ValueError):
            await ssrf.post_json_safe(
                client,
                "https://api.github.com/repos/acme/repo/pulls",
                json_body={"title": "x"},
            )
    finally:
        await client.aclose()


@pytest.mark.asyncio
async def test_post_json_safe_posts_json(monkeypatch):
    monkeypatch.setattr(ssrf, "assert_safe_url", lambda _url: None)
    captured: dict[str, object] = {}

    def handler(request: httpx.Request) -> httpx.Response:
        captured["method"] = request.method
        captured["body"] = request.content
        return httpx.Response(201, json={"ok": True})

    client = httpx.AsyncClient(transport=httpx.MockTransport(handler), follow_redirects=False)
    try:
        resp = await ssrf.post_json_safe(
            client,
            "https://api.github.com/repos/acme/repo/pulls",
            json_body={"title": "x"},
            headers={"Authorization": "Bearer t"},
        )
        assert resp.status_code == 201
        assert captured["method"] == "POST"
        assert b'"title":"x"' in captured["body"]  # type: ignore[operator]
    finally:
        await client.aclose()


def _status_req(provider="github", number=7):
    return ig.PullRequestStatusRequest(
        provider=provider,
        host="github.com" if provider == "github" else "gitlab.com",
        path="acme/repo",
        number=number,
        token="secret-token",
    )


@pytest.mark.asyncio
async def test_github_status_returns_merged_and_checks(monkeypatch):
    calls: list[str] = []

    async def fake_get(client, url, headers=None, **kwargs):
        calls.append(url)
        if url.endswith("/pulls/7"):
            return httpx.Response(200, json={
                "state": "closed", "merged": True, "html_url": "https://github.com/acme/repo/pull/7",
                "head": {"sha": "abc123"},
            })
        return httpx.Response(200, json={"state": "success"})

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "fetch_url_safe", fake_get)

    out = await ig._github_status("https://api.github.com", "acme/repo", _status_req())
    assert out["state"] == "merged"
    assert out["checks_state"] == "success"
    assert out["merged"] is True
    assert calls == [
        "https://api.github.com/repos/acme/repo/pulls/7",
        "https://api.github.com/repos/acme/repo/commits/abc123/status",
    ]


@pytest.mark.asyncio
async def test_github_status_error_redacts_token(monkeypatch):
    async def fake_get(client, url, headers=None, **kwargs):
        return httpx.Response(401, text="bad secret-token")

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "fetch_url_safe", fake_get)

    with pytest.raises(HTTPException) as exc:
        await ig._github_status("https://api.github.com", "acme/repo", _status_req())
    assert exc.value.status_code == 502
    assert "secret-token" not in str(exc.value.detail)


@pytest.mark.asyncio
async def test_gitlab_status_reads_pipeline(monkeypatch):
    captured: dict[str, object] = {}

    async def fake_get(client, url, headers=None, **kwargs):
        captured.update(url=url, headers=headers)
        return httpx.Response(200, json={
            "state": "opened", "web_url": "https://gitlab.com/acme/repo/-/merge_requests/3",
            "head_pipeline": {"status": "running"},
        })

    monkeypatch.setattr(ig, "make_safe_async_client", lambda **kw: _DummyClient())
    monkeypatch.setattr(ig, "fetch_url_safe", fake_get)

    out = await ig._gitlab_status("https://gitlab.com", "acme/repo", _status_req("gitlab", 3))
    assert captured["url"] == "https://gitlab.com/api/v4/projects/acme%2Frepo/merge_requests/3"
    assert captured["headers"]["PRIVATE-TOKEN"] == "secret-token"
    assert out == {
        "state": "opened", "checks_state": "running", "merged": False,
        "url": "https://gitlab.com/acme/repo/-/merge_requests/3",
    }
