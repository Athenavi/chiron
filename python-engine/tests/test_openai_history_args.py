"""历史里的 `tool_calls[].arguments` 不是合法 JSON 时，OpenAI 兼容路径**不能整轮 400**。

**这个文件钉住的缺陷**

用户侧现象：

    provider opencode-go stream failed: BadRequestError: Error code: 400 -
    Upstream request failed: [400001] The request is invalid:
    the function.arguments of an assistant tool call is not valid JSON.

与 Anthropic 侧（``test_anthropic_history_args.py``）同源：半截 arguments 有两条
现实来源 ——

1. ``finish_reason=length``：模型输出被 ``max_tokens`` 截断，arguments 写到一半；
2. 历史回填缺参数（``history_writer`` 查不到 tool_calls 行时 arguments 为空串）。

它们都被写进历史，而**历史每轮重发**：OpenAI 兼容网关会解析每条
``assistant.tool_calls[].function.arguments``，一旦不是合法 JSON 就整轮 400，
且此后每一轮都再失败 —— 会话直接不可用。

修法（``gateway/provider.py::normalize_tool_arguments`` + OpenAI 兼容族序列化）：

* 合法 JSON object → **原样**保留字节；
* 空串 / None → ``"{}"``；
* 坏 JSON / 合法但非 object → 包成 ``{"_raw": <头部>, "_note": <标注>}`` 的
  合法 object 字符串（不抛、不丢，配对完整，模型认得出被截断过）。
"""

from __future__ import annotations

import json

from app.gateway.provider import ChatMessage, ToolCall, normalize_tool_arguments
from app.providers.named import NamedOpenAIProvider
from app.providers.responses import ResponsesProvider

#: 被 max_tokens 截断的真实形态
TRUNCATED = '{"path": "a.txt", "content": "hel'


def _history(arguments: object) -> list[ChatMessage]:
    """assistant(tool_calls) + 配对的 tool 结果 —— 一条合法的历史往返。"""
    return [
        ChatMessage(role="user", content="write a file"),
        ChatMessage(
            role="assistant",
            content="",
            tool_calls=[
                ToolCall(id="call_1", name="write_file", arguments=arguments)  # type: ignore[arg-type]
            ],
        ),
        ChatMessage(role="tool", content="error: truncated", tool_call_id="call_1"),
    ]


def _outbound(messages: list[ChatMessage]) -> list[dict]:
    provider = NamedOpenAIProvider("opencode-go", api_key="sk-fake-for-test")
    kwargs = provider._build_kwargs(messages, "glm-5", 1024, 0.5, None)
    return kwargs["messages"]


def _arguments(messages: list[ChatMessage]) -> str:
    out = _outbound(messages)
    assistant = next(m for m in out if m["role"] == "assistant")
    return assistant["tool_calls"][0]["function"]["arguments"]


def test_truncated_arguments_are_sent_as_valid_json():
    """核心回归：修复前这里把半截 JSON 原样发给上游 ⇒ 400。"""
    sent = _arguments(_history(TRUNCATED))

    parsed = json.loads(sent)
    assert isinstance(parsed, dict)
    assert "a.txt" in json.dumps(parsed, ensure_ascii=False), "原文头部要保留，模型才认得出"
    assert parsed.get("_note"), "必须标注这不是一份可用的参数"


def test_valid_object_arguments_pass_through_unchanged():
    """正对照：正常参数必须**逐字节**原样透传（重排键会破坏前缀缓存）。"""
    args = '{ "path" : "a.txt",  "content": "hello" }'
    assert _arguments(_history(args)) == args


def test_empty_arguments_become_empty_object():
    """历史回填缺参数（空串）不是合法 JSON，必须变成 "{}"。"""
    assert _arguments(_history("")) == "{}"
    assert _arguments(_history(None)) == "{}"


def test_non_object_json_is_wrapped():
    """合法 JSON 但不是 object（数组等）：包一层 `_raw`，模型仍能认出原文。"""
    sent = _arguments(_history("[1, 2]"))

    parsed = json.loads(sent)
    assert isinstance(parsed, dict)
    assert "_raw" in parsed


def test_dict_arguments_are_serialized():
    sent = _arguments(_history({"path": "a.txt"}))

    assert json.loads(sent) == {"path": "a.txt"}


def test_tool_call_identity_and_pairing_are_preserved():
    """不能靠"丢掉坏的那条"止血 —— 与 tool_result 失配同样是 400。"""
    out = _outbound(_history(TRUNCATED))

    assistant = next(m for m in out if m["role"] == "assistant")
    tc = assistant["tool_calls"][0]
    assert tc["id"] == "call_1"
    assert tc["type"] == "function"
    assert tc["function"]["name"] == "write_file"
    tool = next(m for m in out if m["role"] == "tool")
    assert tool["tool_call_id"] == "call_1"


def test_normalized_arguments_are_stable_across_calls():
    """历史每轮重发：同一坏参数重复归一化结果一致（不会越包越深）。"""
    once = normalize_tool_arguments(TRUNCATED, call_id="call_1")
    twice = normalize_tool_arguments(once, call_id="call_1")
    assert once == twice


def test_raw_dict_messages_are_fixed_without_mutating_input():
    """传裸 dict 消息时也不能原地改调用方的对象。"""
    raw = {
        "role": "assistant",
        "content": "",
        "tool_calls": [
            {
                "id": "call_1",
                "type": "function",
                "function": {"name": "write_file", "arguments": TRUNCATED},
            }
        ],
    }
    out = _outbound([raw])

    json.loads(out[0]["tool_calls"][0]["function"]["arguments"])
    assert raw["tool_calls"][0]["function"]["arguments"] == TRUNCATED


def test_responses_payload_normalizes_arguments_too():
    """Responses 路径的 function_call.arguments 同样会被上游解析 —— 同一口径兜底。"""
    provider = ResponsesProvider(api_key="sk-fake-for-test")
    payload = provider.build_payload(_history(TRUNCATED), "gpt-5", stream=True)

    item = next(i for i in payload["input"] if i["type"] == "function_call")
    parsed = json.loads(item["arguments"])
    assert isinstance(parsed, dict)
    assert "a.txt" in json.dumps(parsed, ensure_ascii=False)


def test_stored_history_arguments_are_repaired_on_read():
    """存量会话（数据库里躺着半截 arguments）在读取时自愈，不是只靠出站兜底。"""
    from app.agent.history_writer import _repair_tool_arguments

    messages = [
        {
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "call_1", "name": "write_file", "arguments": TRUNCATED},
                {"id": "call_2", "name": "noop", "arguments": ""},
            ],
        },
        {"role": "tool", "content": "error", "tool_call_id": "call_1"},
    ]

    _repair_tool_arguments(messages)

    calls = messages[0]["tool_calls"]
    parsed = json.loads(calls[0]["arguments"])
    assert isinstance(parsed, dict)
    assert "a.txt" in json.dumps(parsed, ensure_ascii=False)
    assert calls[1]["arguments"] == "{}"
    # 配对/其他字段原样保留
    assert calls[0]["id"] == "call_1" and calls[0]["name"] == "write_file"
    assert messages[1]["tool_call_id"] == "call_1"
