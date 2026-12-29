"""LLM 错误响应必须显式暴露，不能被伪装成空成功或占位文本。

现场故障（同日复测）：
- ``task_decompose`` → ``[LLM error]``：硬编码 ``gpt-4o-mini`` 无 provider，占位串还被当成 output；
- ``skill_generate`` → ``LLM returned no content``：``finish_reason="error"`` 被当成空串；
- ``vision_analyze`` / ``file_analyzer`` → ``{"success": True, "analysis": ""}``；
- ``best_of_n`` judge 用 ``settings.default_model``（claude-sonnet）没有 provider。
"""

from __future__ import annotations

from app.gateway.provider import ChatResponse
from app.media.analyzer import analyze_image
from app.tools import pm


class _ErrGateway:
    def __init__(self, message: str = "no provider available for model=x") -> None:
        self.message = message
        self.calls: list[dict] = []

    async def chat(self, messages, model="", **kwargs):
        self.calls.append({"messages": messages, "model": model, **kwargs})
        return ChatResponse(
            content="",
            finish_reason="error",
            provider="none",
            model=model,
            message=self.message,
        )


async def test_task_decompose_surfaces_llm_error(monkeypatch):
    gw = _ErrGateway("no provider available for model=glm")
    monkeypatch.setattr(pm, "_gateway", gw)
    monkeypatch.setattr(pm, "_default_model", "")

    out = await pm.task_decompose("some prd")

    assert "output" not in out
    assert "error" in out and "no provider available for model=glm" in out["error"]


async def test_pm_model_follows_session_model(monkeypatch):
    gw = _ErrGateway()
    monkeypatch.setattr(pm, "_gateway", gw)
    monkeypatch.setattr(pm, "_default_model", "")
    monkeypatch.setattr(
        "app.tools.context.get_tool_context",
        lambda key, default=None: "deepseek-chat" if key == "llm_model" else default,
    )

    await pm.prd_generate("todo app")

    assert gw.calls[0]["model"] == "deepseek-chat"


async def test_skill_generate_surfaces_finish_reason_error(monkeypatch):
    from app.skill.generate import generate_skill_md

    class _ErrGw:
        async def chat(self, *, messages, model="", max_tokens=0):
            return ChatResponse(
                content="",
                finish_reason="error",
                provider="none",
                model=model,
                message="no provider available for model=claude-sonnet-4-20250514",
            )

    async def _get_gateway():
        return _ErrGw()

    monkeypatch.setattr("app.main.get_gateway", _get_gateway)

    outcome = await generate_skill_md(description="summarize text", name="summarize-text")

    assert outcome.ok is False
    assert "no provider available" in (outcome.error or "")
    assert "no content" not in (outcome.error or "")


async def test_analyze_image_surfaces_error_response(monkeypatch):
    monkeypatch.delenv("VISION_MODEL", raising=False)
    gw = _ErrGateway("no provider available for model=gpt-4o")

    out = await analyze_image("https://example.com/a.png", gateway=gw)

    assert out["success"] is False
    assert "no provider available" in out["error"]


async def test_analyze_image_default_model_not_hardcoded_gpt4o(monkeypatch):
    monkeypatch.delenv("VISION_MODEL", raising=False)
    from app.config import settings

    monkeypatch.setattr(settings, "default_model", "deepseek-chat", raising=False)
    gw = _ErrGateway()

    await analyze_image("https://example.com/a.png", gateway=gw)

    assert gw.calls[0]["model"] == "deepseek-chat"


async def test_analyze_image_explicit_model_wins(monkeypatch):
    monkeypatch.setenv("VISION_MODEL", "vision-env-model")
    gw = _ErrGateway()

    await analyze_image("https://example.com/a.png", gateway=gw, model="session-model")

    assert gw.calls[0]["model"] == "session-model"
