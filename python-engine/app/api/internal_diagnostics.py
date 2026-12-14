"""只读诊断（内网端点，`X-Internal-Token` 保护）。

后台「自诊断」页要把「配了但不生效」聚合成一份清单，其中一项是**必需表在不在**。
这份清单的权威定义在引擎侧（``app/db.py::REQUIRED_TABLES``），启动自检
（``ensure_tables``）用的就是它；网关**不复制**这份清单 —— 复制的下场是两边
漂移：迁移改了、引擎改了，而网关那副本还是旧的，页面于是对着一张"表都在"的
报告排查一个真实的 ``relation does not exist``。

所以这里把启动自检的结论单独开一个只读端点回给网关：

- ``GET /internal/diagnostics/tables``

三件事刻意分开说清：

1. **只读**：只查 ``information_schema``，不建表、不跑迁移。建表唯一权威是
   Alembic（``migrations/versions/``）。
2. **不复用 ``ensure_tables()``**：那个函数只回一个 bool，日志里有缺失表名但
   端点拿不到 —— 页面就只能说"缺表"而不能说"缺哪几张"。
3. **DB 连不上不是 500**：``checked=false`` + ``detail`` 表达"没法判定"。
   ""表都不在"与"看不见"在排障时结论相反，用 5xx 表达会让页面把前者读成后者。
"""

from __future__ import annotations

import logging
from typing import Any

from fastapi import APIRouter, Depends

from app.api.deps import require_internal_token
from app.db import REQUIRED_TABLES, get_pool

logger = logging.getLogger(__name__)

router = APIRouter(tags=["internal"])


@router.get(
    "/internal/diagnostics/tables",
    dependencies=[Depends(require_internal_token)],
)
async def diagnostics_tables() -> dict[str, Any]:
    """必需表存在性（与引擎启动自检同源清单，只读 information_schema）。"""
    required = list(REQUIRED_TABLES)
    try:
        pool = get_pool()
        rows = await pool.fetch(
            """
            SELECT table_name
              FROM information_schema.tables
             WHERE table_schema = 'public'
            """
        )
        existing = {str(row["table_name"]) for row in rows}
    except Exception as exc:  # noqa: BLE001 - 数据库不可达属于"无法判定"，不是 500
        logger.warning("diagnostics: read information_schema failed: %s", exc)
        return {
            "checked": False,
            "required_count": len(required),
            "present": [],
            "missing": [],
            "missing_count": 0,
            "detail": f"无法读取 information_schema: {exc}",
        }

    missing = [t for t in required if t not in existing]
    return {
        "checked": True,
        "required_count": len(required),
        "present_count": len(required) - len(missing),
        "missing": missing,
        "missing_count": len(missing),
        "detail": "" if not missing else "缺少必需表，请执行 alembic upgrade head",
    }


@router.get(
    "/internal/diagnostics/extensions",
    dependencies=[Depends(require_internal_token)],
)
async def diagnostics_extensions() -> dict[str, Any]:
    """已加载扩展的统一描述（部署级 + 内置包），只读。

    为什么由引擎回答而不是网关自己拼：``provides`` 必须来自**实际注册结果**
    （工具进了注册表、路由挂进了 CompositeBackend、技能挂进了技能源），而只有引擎
    知道这些。网关复制一份判断等于让"配了但没生效"重新变得不可见。

    三个刻意的选择：

    1. **失败不 500**：任何一侧读不出来都只影响对应条目集合，``detail`` 说明原因。
       诊断页的价值是"立刻给结论"，把整页打挂等于连能看到的那些也丢掉了。
    2. **回吐能力白名单**：``known_provides`` / ``executable_provides`` 让网关能
       当场发现"引擎提供了一个网关不认识的词"，而不是静默不显示。
    3. **不返回本地绝对路径**：``entry`` 对部署级是清单里的相对引用，对内置包是
       相对包目录。绝对路径进 API 等于泄露部署机目录结构。
    """
    from app.plugins import descriptor
    from app.plugins.extension_registry import all_descriptors

    detail = ""
    try:
        descriptors = [d.to_dict() for d in all_descriptors()]
    except Exception as exc:  # noqa: BLE001 - 诊断端点不因单侧异常整体失败
        logger.warning("diagnostics: read extension descriptors failed: %s", exc)
        descriptors = []
        detail = f"读取扩展描述失败: {exc}"

    by_source: dict[str, int] = {}
    for item in descriptors:
        source = str(item.get("source") or "")
        by_source[source] = by_source.get(source, 0) + 1

    return {
        "extensions": descriptors,
        "count": len(descriptors),
        "by_source": by_source,
        "known_provides": sorted(descriptor.KNOWN_PROVIDES),
        "executable_provides": sorted(descriptor.EXECUTABLE_PROVIDES),
        "detail": detail,
    }
