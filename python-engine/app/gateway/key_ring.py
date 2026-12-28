"""KeyRing —— 引擎侧 LLM 密钥环（集中派 DR 的引擎运行时组件，V2：Redis Lua 原子取 key）。

权威分层（与 internal/api/llm_keys.go 一致）：
- **DB 是权威**：网关 `syncProviderKeyset` 把 `llm:keys:{provider}` 这个 HASH 整体替换成
  库里当前 key，字段值带 `{"k": 密文, "s": 权威状态, "w": 权重}`；`s` 只有管理员能改
  （active / rate_limited / circuit_open）。`k` 是 **v1/v2 密文**（H20：Redis 会持久化，
  镜像里不放明文）；引擎在选出 key 后用 APP_SECRET / KMS_KEK_KEYS 解开。
  无前缀的历史值按明文处理，升级不需清缓存。
- **Redis 镜像是每次取 key 的唯一仲裁**：本类不再维护进程内的"本地环 + freshness 缓存"，
  `get_key`/`report_failure` 各自跑一段**只碰这一个 HASH 键**的 Lua 脚本，读写都在服务端原子完成。

为什么要 Redis 侧原子（V1 的三个真实缺陷，DR §5.1/§5.2 的 A1/A2/B1）：
- **A1 公平性**：V1 `get_key` 先 `active_keys()`（释放锁）、取队头、再重新拿锁把它挪到队尾 ——
  读与改之间有 await 间隙，同实例并发协程会都看到同一个队头、都打同一把 key；各实例本地环又各转各的。
  V2 把"选哪把 + 记账"收进一段 EVAL：按**最小 last-used（LRU）**在可用 key 里选，选完立刻把它的
  `u` 写成当前时间 —— 跨实例、跨协程都是严格轮转，无竞态。
- **A2 熔断不可自愈 / 冷却不跨实例**：V1 达阈值把 `s` 写成 `circuit_open`，而放行只看 `s=="active"`，
  冷却时间戳 `c` 只用来"额外排除"、从不用来"重新放行" ⇒ 一次限流风暴能把好 key 永久退役，
  直到管理员重新同步；进程内 30s 冷却从不写 Redis，别的实例照样打；共享计数 `incr`+`expire` 两次调用，
  中间崩溃就留下一个没有 TTL、永不复位的计数键。V2：**引擎不再改 `s`**（`s` 归管理员），自动停用
  只在 active key 上盖一个**到期时间戳 `c`**（软 30s、达阈值 60s），取 key 把 `c<=now` 当已恢复 ⇒ 自愈；
  冷却/失败窗口都写进同一个共享 HASH ⇒ 跨实例立即可见；失败计数 `f`/`ft` 也并进字段 payload，
  在一段 EVAL 里"读-改-写" ⇒ 原子、且不再有无 TTL 的孤儿计数键。
- **B1 单一状态源**：选 key 的路径不再有本地镜像与 freshness 缓存，四状态源收敛为
  "DB 权威 `s` + 引擎瞬态 `c/u/f/ft`"，且管理员整体同步会顺带清掉瞬态（罕见、且能自愈）。

Cluster 约束：引擎虽是单连接 `redis.asyncio.Redis`，但网关按多 master 路由这些键
（见 internal/api/model_discovery.go 的 "各 master" 注释）。为对任何拓扑都安全，
**每段 EVAL 只碰一个键**（该 provider 的 HASH）——所以计数器/LRU 游标只能写进 HASH 的字段 payload，
不能用独立的 `llm:rr:` / `llm:fail:` 键（那会与 HASH 落不同 slot 触发 CROSSSLOT）。

Redis 不可用 / 镜像为空：退回 env 种子（`settings.xxx_api_key`，进程内 LRU 轮转 + 软冷却），
与 Redis 故障降级语义一致（DR §9）。
"""
from __future__ import annotations

import asyncio
import json
import logging
import re
import time
from typing import Any

from app.redis_keys import rkey

logger = logging.getLogger(__name__)

LLM_KEY_HASH_PREFIX = rkey("llm:keys:")

# 共享失败计数窗口（秒）与停用阈值（窗口用字段里的 ft 时间戳模拟，不依赖键 TTL）。
FAIL_WINDOW = 60
FAIL_THRESHOLD = 5
# 自动冷却时间窗（秒）：单次失败软冷却 / 达阈值升级冷却。都写成到期时间戳 c，到期即自愈。
COOLDOWN_SOFT = 30
COOLDOWN_HARD = 60


class NoUsableKeyError(RuntimeError):
    """KeyRing 里一把可用 key 都没有 —— **在本机抛错，绝不拿占位 key 打上游**。

    此前的静默回退会构造出一句真·上游 401（掩码尾缀是占位 key 的 `aged`），前端按
    "上游说 key 无效"分类后引导用户去改一把**其实有效**的 key，而且每条失败消息都重弹一次。
    消息体里带固定标记 `no_usable_key` 与计数，前端按标记分类，不再靠状态码猜。

    **必须携带最后一条上游原因**（`last_error`）：`cooling=1` 只说明"这把 key 刚被冷却"，
    真正的原因在上一跳（例如 `400 … isn't included in OpenCode Go`）。不带它，
    用户看到的就是 `no_usable_key … cooling=1` 这种与根因无关的诊断 —— 实测现场
    子 Agent 全部 failed 时，两条错误里只有这条出现，反而把"模型不在套餐内"埋掉了。
    """

    def __init__(
        self, provider: str, diag: dict[str, Any], last_error: str = ""
    ) -> None:
        self.provider = provider
        self.configured = int(diag.get("configured") or 0)
        self.blocked = int(diag.get("blocked") or 0)
        self.cooling = int(diag.get("cooling") or 0)
        self.retry_after_seconds = float(diag.get("retry_after") or 0.0)
        #: 上一跳的真实原因（已脱敏截断）；空串 = 本次进程内没有观察到上游错误。
        self.last_error = (last_error or last_error_of(provider) or "").strip()
        message = (
            f"no_usable_key provider={provider} configured={self.configured} "
            f"blocked={self.blocked} cooling={self.cooling} "
            f"retry_after_seconds={self.retry_after_seconds:.0f}"
        )
        if self.last_error:
            message += f" last_error={self.last_error}"
        super().__init__(message)


#: provider → (单调时间, 最近一次上游错误摘要)。进程内即可满足"下一跳能说出真实原因"：
#: 取 key 失败与上游报错发生在同一进程、相邻两次请求里；跨实例的权威诊断仍在日志。
_LAST_ERRORS: dict[str, tuple[float, str]] = {}
#: 只认这么近的原因 —— 十分钟前的 400 与现在的"没 key"未必相关，说错方向比不说更糟。
LAST_ERROR_TTL_SECONDS = 600.0
LAST_ERROR_MAX_CHARS = 300


def _sanitize_reason(text: str) -> str:
    """把上游错误压成一行、去掉 URL 与密钥、截断 —— 它会被写进用户可见的错误消息。"""
    summary = " ".join(str(text or "").split())
    # URL 里的 token / workspace id 属于内容面（OpenCode 的提示里就带 console 链接）
    summary = re.sub(r"https?://\S+", "[url]", summary)
    try:
        from app.subagent.redact import redact_text

        summary, _ = redact_text(summary)
    except Exception:  # noqa: BLE001 - 脱敏层不可用不得阻断报错
        pass
    if len(summary) > LAST_ERROR_MAX_CHARS:
        summary = summary[: LAST_ERROR_MAX_CHARS - 1] + "…"
    return summary


def note_last_error(provider: str, error: BaseException | str) -> None:
    """记下该 provider 最近一次上游错误（供随后的 `NoUsableKeyError` 说明真实原因）。

    打点失败绝不影响调用路径：这里只写一个进程内字典。
    """
    if not provider:
        return
    try:
        text = error if isinstance(error, str) else f"{type(error).__name__}: {error}"
        _LAST_ERRORS[provider] = (time.monotonic(), _sanitize_reason(text))
    except Exception:  # noqa: BLE001
        pass


def last_error_of(provider: str, *, now: float | None = None) -> str:
    """取最近一次上游错误摘要（过期或未记录返回空串）。"""
    item = _LAST_ERRORS.get(provider)
    if item is None:
        return ""
    ts, text = item
    if (now if now is not None else time.monotonic()) - ts > LAST_ERROR_TTL_SECONDS:
        return ""
    return text


def clear_last_error(provider: str = "") -> None:
    """测试/管理员重置用：清掉（指定 provider 的）最近上游错误。"""
    if provider:
        _LAST_ERRORS.pop(provider, None)
    else:
        _LAST_ERRORS.clear()


def _key_id(provider: str, key: str) -> str:
    import hashlib

    return hashlib.sha256(f"{provider}:{key}".encode()).hexdigest()[:12]


# 单键原子取 key：HGETALL 该 provider 的 HASH，筛出可用（s==active 且冷却已到期），
# 按最小 last-used（u）选一把（LRU ⇒ 严格轮转），把它的 u 写成当前时间后返回 {digest, 明文}。
# 无可用 key 返回 nil。只碰 KEYS[1] 一个键 ⇒ Cluster 安全。
_PICK_SCRIPT = """
local now = tonumber(ARGV[1])
local flat = redis.call('HGETALL', KEYS[1])
local best_field, best_key, best_cw = nil, nil, nil
local total = 0
local updates = {}
for i = 1, #flat, 2 do
  local field = flat[i]
  local ok, o = pcall(cjson.decode, flat[i + 1])
  if ok and type(o) == 'table' and (o.s or 'active') == 'active' then
    local k = o.k
    local c = tonumber(o.c) or 0
    -- M27：权重缺省 1（老字段没有 w ⇒ 与"每把等权"的旧行为一致）；
    -- w <= 0 表示**不参与选择**（管理员用它把流量从某把 key 上摘掉）。
    local w = tonumber(o.w) or 1
    if k and k ~= '' and w > 0 and (c == 0 or c <= now) then
      local cw = (tonumber(o.cw) or 0) + w
      o.cw = cw
      total = total + w
      updates[#updates + 1] = {field, cw}
      if best_cw == nil or cw > best_cw then best_field = field; best_key = k; best_cw = cw end
    end
  end
end
if best_field == nil then return nil end
-- 落盘：**所有参与者**的 cw 前移，选中者再减 total（smooth WRR 的定义）。
-- 只写选中者是错的：那样其它 key 的 cw 永远停在原地，下一次还会选同一把。
for j = 1, #updates do
  local field = updates[j][1]
  local cw = updates[j][2]
  local ok2, o2 = pcall(cjson.decode, redis.call('HGET', KEYS[1], field))
  if ok2 and type(o2) == 'table' then
    o2.cw = cw
    if field == best_field then
      o2.cw = cw - total
      o2.u = now
    end
    redis.call('HSET', KEYS[1], field, cjson.encode(o2))
  end
end
return {best_field, best_key}
"""

# 单键原子失败上报：把 digest 字段的窗口化失败计数 +1，盖软冷却 c=now+soft；
# 达阈值则升级为 hard 冷却并复位窗口。绝不缩短一个已存在的更长冷却。
# 返回值：-1 = 该 digest 不在本 HASH（例如 -anthropic 变体把上游 key 存在基础 provider 下，
# 调用方换源重试）；0 = 记了一次软冷却；1 = 本次触达阈值、升级为硬冷却。
_FAIL_SCRIPT = """
local field = ARGV[1]
local now = tonumber(ARGV[2])
local soft = tonumber(ARGV[3])
local hard = tonumber(ARGV[4])
local win = tonumber(ARGV[5])
local thr = tonumber(ARGV[6])
local raw = redis.call('HGET', KEYS[1], field)
if not raw then return -1 end
local ok, o = pcall(cjson.decode, raw)
if not ok or type(o) ~= 'table' then return -1 end
local f = tonumber(o.f) or 0
local ft = tonumber(o.ft) or 0
if ft == 0 or (now - ft) > win then f = 0; ft = now end
f = f + 1
local cd = soft
local escalated = 0
if f >= thr then cd = hard; f = 0; ft = 0; escalated = 1 end
o.f = f
o.ft = ft
local until_ts = now + cd
local cur = tonumber(o.c) or 0
if until_ts > cur then o.c = until_ts end
redis.call('HSET', KEYS[1], field, cjson.encode(o))
return escalated
"""


class KeyRing:
    """LLM 密钥环（V2：Redis 为每次取的原子仲裁；env 种子仅作降级兜底）。"""

    def __init__(
        self,
        redis: Any = None,
        env_seeds: dict[str, list[str]] | None = None,
        app_secret: str = "",
    ) -> None:
        self._redis = redis
        self._env = env_seeds or {}
        #: H20：Redis 镜像里的 `k` 是**密文**（v1 / v2 信封，与网关 internal/kms 同构）。
        #: 解密只在选出一把之后做一次，不改变 Redis 侧"单键原子选 key"的语义。
        self._app_secret = app_secret or ""
        # env 兜底路径（无 Redis）用的进程内 LRU 游标与软冷却：digest -> epoch。
        self._env_used: dict[str, float] = {}
        self._env_cool: dict[str, float] = {}
        #: M27 smooth WRR 的进程内游标（digest → current_weight）。与 Redis 侧的 `cw` 字段
        #: 同一套算法 —— 两条路径的分配行为必须一致，否则 Redis 抖一下流量分配就变样。
        self._env_cw: dict[str, int] = {}
        self._lock = asyncio.Lock()

    def set_env_seeds(self, env_seeds: dict[str, list[str]]) -> None:
        """运行期更新 env 种子（新配置的 ``{provider}_api_key`` 覆盖落库后立即生效）。

        只替换种子表；``_env_used``/``_env_cool`` 里按键指纹记的冷却状态保留，
        不会因为配置刷新把刚失败的 key 立刻复活。
        """
        self._env = {str(k): [str(v) for v in values] for k, values in env_seeds.items() if values}

    @staticmethod
    def _sources(provider: str) -> list[str]:
        """同产品协议变体共享一把上游 key：`X-anthropic` 取不到时回退读 `X`。

        `_resolve_client` 拿不到 key 会静默回退到 placeholder ⇒ 用假 key 打上游得 401，
        而真 key 其实挂在基础 provider 下。按命名约定补一次回退源。
        """
        sources = [provider]
        if provider.endswith("-anthropic"):
            sources.append(provider[: -len("-anthropic")])
        return sources

    def _decode_key(self, value: Any, provider: str = "") -> str:
        """把 Redis 里的 `k` 还原成明文；解不开返回空串（该把 key 视为不可用）。

        `v1:`/`v2:` 前缀是**密文标记**；无前缀的历史值按明文处理（兼容旧镜像）。
        解不开时绝不回退成"把密文当 key 用"：那会拿一条 `v2:...` 去打上游，
        既泄漏密文形态，又必然 401。
        """
        text = str(value or "")
        if not text:
            return ""
        if not (text.startswith("v1:") or text.startswith("v2:")):
            return text
        try:
            from app.knowledge.crypto import decrypt_secret

            return decrypt_secret(text, self._app_secret)
        except Exception as exc:  # noqa: BLE001 - 单条坏 key 不得阻断整份镜像
            logger.warning(
                "KeyRing: cannot decrypt key material for provider=%s (%s); key skipped",
                provider,
                type(exc).__name__,
            )
            return ""

    @staticmethod
    def _usable(obj: Any, now: float) -> tuple[str, float] | None:
        """从一条字段 payload 判可用：s 必须 active（引擎不改 s），且冷却时间戳到期。"""
        if not isinstance(obj, dict):
            return None
        if str(obj.get("s") or "active") != "active":
            return None
        key = str(obj.get("k") or "")
        if not key:
            return None
        try:
            cooldown = float(obj.get("c") or 0.0)
        except (TypeError, ValueError):
            cooldown = 0.0
        if cooldown and now < cooldown:
            return None
        return key, cooldown

    def _env_digests(self, provider: str) -> dict[str, dict[str, Any]]:
        out: dict[str, dict[str, Any]] = {}
        for key in self._env.get(provider, []):
            out[_key_id(provider, key)] = {"key": key}
        return out

    async def _usable_from_hash(self, provider: str, now: float) -> list[dict[str, Any]]:
        """读取该 provider 的 HASH，返回可用 {key,id} 列表（仅用于健康检查/兜底列举，不做记账）。"""
        if self._redis is None:
            return []
        raw = await self._redis.hgetall(f"{LLM_KEY_HASH_PREFIX}{provider}")
        out: list[dict[str, Any]] = []
        for digest, payload in (raw or {}).items():
            digest = digest.decode() if isinstance(digest, bytes) else digest
            try:
                obj = json.loads(payload.decode() if isinstance(payload, bytes) else payload)
            except (ValueError, TypeError):
                continue
            usable = self._usable(obj, now)
            if usable:
                key = self._decode_key(usable[0], provider)
                if key:
                    out.append({"key": key, "id": digest})
        return out

    async def active_keys(self, provider: str) -> list[dict[str, Any]]:
        """该 provider 当前可用 key 列表；Redis 镜像优先，取不到再退 env 种子。"""
        now = time.time()
        if self._redis is not None:
            for src in self._sources(provider):
                try:
                    keys = await self._usable_from_hash(src, now)
                except Exception as exc:  # noqa: BLE001 - Redis 抖动退到 env，行为与降级文档一致
                    logger.warning("KeyRing active_keys refresh failed: %s", exc)
                    keys = []
                if keys:
                    return keys
        return self._env_active(provider, now)

    async def diagnose(self, provider: str) -> dict[str, Any]:
        """取不到 key 的**原因**（只读、不记账）：一把都没配 ≠ 配了但都在冷却。

        这两件事用户该做的动作完全相反（前者去配 key，后者等几十秒重发），
        合成一句"key 无效"就是把人往错的方向推。
        """
        now = time.time()
        out: dict[str, Any] = {"configured": 0, "blocked": 0, "cooling": 0, "retry_after": 0.0}
        sources: list[dict[str, Any]] = []
        if self._redis is not None:
            for src in self._sources(provider):
                try:
                    raw = await self._redis.hgetall(f"{LLM_KEY_HASH_PREFIX}{src}")
                except Exception as exc:  # noqa: BLE001 - 诊断读失败不该改写调用路径
                    logger.warning("KeyRing diagnose read failed: %s", exc)
                    continue
                for payload in (raw or {}).values():
                    try:
                        obj = json.loads(payload.decode() if isinstance(payload, bytes) else payload)
                    except (ValueError, TypeError):
                        continue
                    if isinstance(obj, dict):
                        sources.append(obj)
        sources.extend({"key": k} for k in self._env.get(provider, []))
        for obj in sources:
            out["configured"] += 1
            if str(obj.get("s") or "active") != "active":
                out["blocked"] += 1
                continue
            try:
                cooldown = float(obj.get("c") or 0.0)
            except (TypeError, ValueError):
                cooldown = 0.0
            if cooldown and now < cooldown:
                out["cooling"] += 1
                out["retry_after"] = max(out["retry_after"], cooldown - now)
        return out

    def _env_active(self, provider: str, now: float) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for src in self._sources(provider):
            for digest, item in self._env_digests(src).items():
                if now < self._env_cool.get(digest, 0.0):
                    continue
                out.append({"key": item["key"], "id": digest})
        return out

    async def get_key(self, provider: str) -> dict[str, Any] | None:
        """取一把可用 key：Redis 侧单键 EVAL 原子选（LRU 轮转），Redis 不可用/为空退 env。"""
        now = time.time()
        if self._redis is not None:
            for src in self._sources(provider):
                try:
                    picked = await self._redis.eval(
                        _PICK_SCRIPT, 1, f"{LLM_KEY_HASH_PREFIX}{src}", str(now)
                    )
                except Exception as exc:  # noqa: BLE001 - EVAL 失败（含 Redis 断连）退 env 兜底
                    logger.warning("KeyRing pick EVAL failed (redis unavailable?): %s", exc)
                    continue
                if picked:
                    digest, key = picked[0], picked[1]
                    digest = digest.decode() if isinstance(digest, bytes) else digest
                    key = key.decode() if isinstance(key, bytes) else key
                    plain = self._decode_key(key, src)
                    if plain:
                        return {"key": plain, "id": str(digest)}
                    # 解不开（KEK 不匹配 / 运维删了旧 keyID）⇒ 换下一个来源，
                    # 最终退 env 种子；绝不把密文当 key 返回。
                    continue
        return self._env_pick(provider, now)

    def _env_pick(self, provider: str, now: float) -> dict[str, Any] | None:
        """无 Redis：在 env 种子里按进程内 **smooth WRR** 选一把，跳过软冷却中的。

        与 Redis 侧同一套算法（M27）—— 两条路径的分配行为必须一致，否则"Redis 抖一下"
        就会让流量分配突然变样。权重 0 与冷却中的 key 都不参与，也不计入 total。
        env 种子没有权重概念（它本来就是兜底路径）⇒ 恒按 1 处理。
        """
        cands: list[tuple[str, str, int]] = []
        total = 0
        for src in self._sources(provider):
            for digest, item in self._env_digests(src).items():
                if now < self._env_cool.get(digest, 0.0):
                    continue
                weight = int(item.get("weight") or 1)
                if weight <= 0:
                    continue
                cands.append((digest, item["key"], weight))
                total += weight
        if not cands:
            return None
        best_digest, best_key, best_cw = "", "", 0
        for digest, key, weight in cands:
            cw = self._env_cw.get(digest, 0) + weight
            self._env_cw[digest] = cw
            if best_digest == "" or cw > best_cw:
                best_digest, best_key, best_cw = digest, key, cw
        self._env_cw[best_digest] = best_cw - total
        self._env_used[best_digest] = now
        return {"key": best_key, "id": best_digest}

    async def report_failure(self, provider: str, key: str) -> None:
        """失败上报：Redis 侧单键 EVAL 原子盖冷却/计阈值；无 Redis 退进程内软冷却。"""
        now = time.time()
        if self._redis is not None:
            for src in self._sources(provider):
                field = _key_id(src, key)
                try:
                    hit = await self._redis.eval(
                        _FAIL_SCRIPT,
                        1,
                        f"{LLM_KEY_HASH_PREFIX}{src}",
                        field,
                        str(now),
                        str(COOLDOWN_SOFT),
                        str(COOLDOWN_HARD),
                        str(FAIL_WINDOW),
                        str(FAIL_THRESHOLD),
                    )
                except Exception as exc:  # noqa: BLE001 - 记账失败不应打断调用方
                    logger.warning("KeyRing report_failure EVAL failed: %s", exc)
                    continue
                # -1 = 该 digest 不在此源 HASH，继续下一源；0/1 = 命中并记账（1 表示已达阈值升级）。
                if hit is not None and int(hit) >= 0:
                    if int(hit) == 1:
                        logger.warning(
                            "KeyRing: key auto-cooled to hard window (fail threshold hit) "
                            "provider=%s digest=%s",
                            src,
                            field,
                        )
                    return
        async with self._lock:
            for src in self._sources(provider):
                digest = _key_id(src, key)
                if self._env.get(src):
                    until = now + COOLDOWN_SOFT
                    if until > self._env_cool.get(digest, 0.0):
                        self._env_cool[digest] = until
