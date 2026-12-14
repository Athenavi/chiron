package session

import (
	"context"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
)

// ── Rewind（原地截断重来）───────────────────────────────────────────────
//
// 与 Branch/Fork 的区别：
//   - fork/branch 把一段历史**复制**到新会话，源会话原样保留；
//   - rewind **原地截断**当前会话：第 keep 条之后的消息连同派生状态一并删除。
//
// 为什么 keep 是 1 基、语义为「保留到第 keep 条（含）」：与
// `GET /v1/conversations/{id}/fork-points` 的 `from_index` 完全同义。前端在
// 「从这里分叉」与「回到这里」之间切换时，不该换一套坐标 —— 同一个落点在两个
// 动作里必须指向同一条消息，否则用户会退到意图之外的位置。

// RewindPlan 是一次回退的归一化结果。
//
// 抽成纯函数：这一段最容易错的是边界（keep 与总数的关系决定删几条），
// 而这种判断不该等到事务里才由 SQL 暴露出来。
type RewindPlan struct {
	// Keep 是归一化后的保留条数：keep >= total 时收敛为 total。
	Keep int
	// Noop 表示没有可删的消息（keep >= total）。
	Noop bool
}

// ErrInvalidRewindKeep 表示 keep 参数不合法（非正数）。
//
// 用哨兵值而不是普通错误：API 层要把它映射成 400 而不是 500。靠文案匹配
// 会随文案改动悄悄失效，而失效的表现是"用户参数写错却收到 500"。
var ErrInvalidRewindKeep = errors.New("keep must be greater than 0")

// ErrRewindAnchorNotFound 表示 `up_to_message_id` 指向的消息不在该会话里。
//
// 与 ErrInvalidRewindKeep 分开：一个是「你给的位置已经不存在了」（多半是前端
// 状态过期，重新加载对话即可），一个是「你给的数字不合法」（调用方写错）。
// 混成一个 400，前端就没法判断该提示「刷新重试」还是「修代码」。
var ErrRewindAnchorNotFound = errors.New("rewind anchor message not found")

// ResolveRewindKeep 把「保留到某条消息（含）」换算成 1 基 keep。
//
// 为什么需要它：历史页只拉最近一页，且前端的 ChatItem 与 messages 行数**不同构**
// （assistant 被拆成思考+正文、空内容被过滤掉），前端数不出全局序号。让后端按
// 消息 id 定位，前端就永远不必依赖下标 —— 长会话与存量数据都不会错位。
//
// 换算必须与 `loadRewindScope` 同口径（seq 升序排名）：这里算出的 keep 紧接着
// 交给 PreviewRewind / RewindSession，两处若用不同坐标系，就会出现「预检说删 3 条、
// 实际删 4 条」。
func (m *Manager) ResolveRewindKeep(ctx context.Context, sessionID, userID, messageID string) (int, error) {
	if messageID == "" {
		return 0, ErrRewindAnchorNotFound
	}
	if m.pool == nil {
		return 0, errors.New("database unavailable")
	}
	// 墓碑：已删除的会话不参与任何定位，否则会读出一个即将被清空的位置。
	if m.sessionDeleted(ctx, sessionID) {
		return 0, fmt.Errorf("%w: %s (session deleted)", ErrSessionForbidden, sessionID)
	}
	// 归属判据与 loadRewindScope 一致：user_id 是 varchar，不做 uuid 强转。
	var exists int
	if err := m.pool.QueryRow(ctx,
		`SELECT 1 FROM sessions
		  WHERE id = $1 AND (user_id = NULLIF($2, '') OR user_id IS NULL)`,
		sessionID, userID).Scan(&exists); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return 0, fmt.Errorf("%w: %s", ErrSessionNotFound, sessionID)
		}
		return 0, fmt.Errorf("lookup source session: %w", err)
	}

	var seq int64
	if err := m.pool.QueryRow(ctx,
		`SELECT seq FROM messages WHERE session_id = $1 AND id = $2`,
		sessionID, messageID).Scan(&seq); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return 0, fmt.Errorf("%w: %s in %s", ErrRewindAnchorNotFound, messageID, sessionID)
		}
		return 0, fmt.Errorf("locate rewind anchor: %w", err)
	}

	var keep int
	if err := m.pool.QueryRow(ctx,
		`SELECT count(*) FROM messages WHERE session_id = $1 AND seq <= $2`,
		sessionID, seq).Scan(&keep); err != nil {
		return 0, fmt.Errorf("count rewind anchor rank: %w", err)
	}
	return keep, nil
}

// planRewind 校验参数并归一化保留条数。
func planRewind(keep, total int) (RewindPlan, error) {
	if keep <= 0 {
		return RewindPlan{}, ErrInvalidRewindKeep
	}
	if total < 0 {
		return RewindPlan{}, errors.New("total must not be negative")
	}
	if keep >= total {
		return RewindPlan{Keep: total, Noop: true}, nil
	}
	return RewindPlan{Keep: keep}, nil
}

// RewindResult 是一次回退的产出，供审计与前端提示。
type RewindResult struct {
	SessionID string
	// Kept 是回退后保留的消息条数
	Kept int
	// Deleted 是实际删除的消息条数
	Deleted int
	// RemovedTurns 是因消息被删而失去全部引用的回合数
	RemovedTurns int
	// RemovedToolCalls 是随这些回合一起删掉的工具调用条数
	RemovedToolCalls int
	// RemovedFolds 是被作废的会话折叠摘要条数
	RemovedFolds int
}

// RewindPreview 是回退的只读预检结果。
//
// 存在的理由是「先回滚代码、再截断对话」需要知道**将被删掉哪些回合**，而这段
// 信息只能从待删消息里推出来。让调用方自己写一遍同样的查询，两个实现迟早分叉
// （一个按 seq、一个按 OFFSET），而分叉的后果是回滚到错的还原点。
type RewindPreview struct {
	SessionID string
	Total     int
	Kept      int
	// Noop 为真时 Boundary / DoomedTurns 无意义。
	Noop bool
	// Boundary 是第 Kept 条消息的 seq；seq 大于它的消息会被删除。
	Boundary int64
	// DoomedTurns 是当前会被删掉全部引用的回合，按首次出现的 seq 升序。
	DoomedTurns []string
	// TailTurn 是会话里最后一条消息所属的回合（可能为空）。
	//
	// `keep == total` 时 DoomedTurns 为空，但用户仍可能要求"把最后这一步的代码
	// 改动撤掉"。那种情况下回滚目标是 TailTurn —— 没有它，这类请求只能降级成
	// "什么都没做却返回 200"。
	TailTurn string
}

// rewindQuerier 收窄 pool 与 tx 的公共面：预检走 pool，执行走 tx，
// 两处必须用同一份查询，否则「预检说要删 6 条、实际删了 5 条」。
type rewindQuerier interface {
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
}

// loadRewindScope 校验归属并算出回退边界与待清理回合。
//
// 归属判据与 BranchSession 一致：`user_id` 是 varchar，不做 uuid 强转
// （历史上误转 ::uuid 曾让每次分叉都失败）。
func loadRewindScope(ctx context.Context, q rewindQuerier, sessionID, userID string, keep int) (RewindPreview, error) {
	if _, err := planRewind(keep, 0); err != nil {
		return RewindPreview{}, err
	}
	var exists int
	if err := q.QueryRow(ctx,
		`SELECT 1 FROM sessions
		  WHERE id = $1 AND (user_id = NULLIF($2, '') OR user_id IS NULL)`,
		sessionID, userID).Scan(&exists); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return RewindPreview{}, fmt.Errorf("%w: %s", ErrSessionNotFound, sessionID)
		}
		return RewindPreview{}, fmt.Errorf("lookup source session: %w", err)
	}

	var total int
	if err := q.QueryRow(ctx,
		`SELECT count(*) FROM messages WHERE session_id = $1`, sessionID).Scan(&total); err != nil {
		return RewindPreview{}, fmt.Errorf("count messages: %w", err)
	}
	plan, err := planRewind(keep, total)
	if err != nil {
		return RewindPreview{}, err
	}
	out := RewindPreview{SessionID: sessionID, Total: total, Kept: plan.Keep, Noop: plan.Noop}
	// 最后一条消息所属的回合：`keep == total` 时 DoomedTurns 为空，但"撤掉最后
	// 这一步的代码改动"仍然是用户的合理诉求，回滚目标就是它。
	if total > 0 {
		if err := q.QueryRow(ctx,
			`SELECT COALESCE(turn_id, '') FROM messages
			  WHERE session_id = $1 ORDER BY seq DESC LIMIT 1`,
			sessionID).Scan(&out.TailTurn); err != nil {
			return RewindPreview{}, fmt.Errorf("locate tail turn: %w", err)
		}
	}
	if plan.Noop {
		return out, nil
	}

	// 边界：第 keep 条消息的 seq。
	//
	// 用 seq 而非 OFFSET 序号：seq 是 `ix_messages_session_seq (session_id, seq)`
	// 唯一索引的排序键，直接按它做范围删除能走索引；并发追加的新消息 seq 更大，
	// 天然落在删除范围内，不会出现「删到一半又长出来」的窗口漂移。
	if err := q.QueryRow(ctx,
		`SELECT seq FROM messages WHERE session_id = $1
		  ORDER BY seq ASC OFFSET $2 - 1 LIMIT 1`,
		sessionID, plan.Keep).Scan(&out.Boundary); err != nil {
		return RewindPreview{}, fmt.Errorf("locate rewind boundary: %w", err)
	}

	// 待删回合 = 「在待删区间里有消息」且「在保留区间里一条都不剩」的回合。
	//
	// 两半都不能少：
	//   - 少了前半，会把早先回合一起删掉；
	//   - 少了后半，会把横跨截断点的回合删掉 —— 保留下来的消息随即失去分组，
	//     前端按 turn_id 渲染出一批无处归属的气泡。
	//
	// 注意预检**先于**删除执行，所以这里必须按 seq 关系判断，而不能依赖
	// 「消息已经删干净了」这个事后事实。
	//
	// 按 min(seq) 升序：DoomedTurns[0] 就是「第一条将被删除的消息」所属回合，
	// 也正是工作区应该回到的那个时间点（回滚它的 pre_turn 检查点）。
	rows, err := q.Query(ctx,
		`SELECT t.id::text
		   FROM turns t
		   JOIN messages m ON m.turn_id = t.id AND m.seq > $2
		  WHERE t.session_id = $1
		  GROUP BY t.id
		 HAVING NOT EXISTS (SELECT 1 FROM messages m2
		                     WHERE m2.turn_id = t.id AND m2.seq <= $2)
		  ORDER BY min(m.seq)`,
		sessionID, out.Boundary)
	if err != nil {
		return RewindPreview{}, fmt.Errorf("list doomed turns: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return RewindPreview{}, fmt.Errorf("scan doomed turn: %w", err)
		}
		out.DoomedTurns = append(out.DoomedTurns, id)
	}
	if err := rows.Err(); err != nil {
		return RewindPreview{}, fmt.Errorf("iterate doomed turns: %w", err)
	}
	return out, nil
}

// PreviewRewind 只读预检：返回会被删除的条目，不写任何东西。
func (m *Manager) PreviewRewind(ctx context.Context, sessionID, userID string, keep int) (RewindPreview, error) {
	if m.pool == nil {
		return RewindPreview{}, errors.New("database unavailable")
	}
	if m.sessionDeleted(ctx, sessionID) {
		return RewindPreview{}, fmt.Errorf("%w: %s (session deleted)", ErrSessionForbidden, sessionID)
	}
	return loadRewindScope(ctx, m.pool, sessionID, userID, keep)
}

// RewindSession 把会话原地截断到前 keep 条消息（1 基，含第 keep 条）。
//
// 为什么必须一个事务：消息、回合、工具调用、折叠摘要要同时可见。否则会出现
// 「消息没了但回合还在」（前端按回合分组渲染出空卡片），或「摘要仍覆盖着已删除
// 的原文」（后续压缩把它当既有上下文继续使用）。
//
// 明确不做的事：
//   - 不删 `project_checkpoints`：检查点是用户可见的还原点资产，删对话不该连带
//     销毁它。要不要回滚工作区，由调用方在截断**之前**单独决定。
//   - 不删计费/用量记录：已经发生的用量是事实，不因用户回退对话而抹掉。
//   - 不清 `pending_interactions`：本方法要求调用方先确保没有在途 run（见
//     ConversationHandler.Rewind），在途状态清理走既有的取消/中断链路。
func (m *Manager) RewindSession(ctx context.Context, sessionID, userID string, keep int) (RewindResult, error) {
	if _, err := planRewind(keep, 0); err != nil {
		return RewindResult{}, err
	}
	if m.pool == nil {
		return RewindResult{}, errors.New("database unavailable")
	}
	// 墓碑：已删除会话拒绝任何写入路径，回退也算写入。
	if m.sessionDeleted(ctx, sessionID) {
		return RewindResult{}, fmt.Errorf("%w: %s (session deleted)", ErrSessionForbidden, sessionID)
	}

	tx, err := m.pool.Begin(ctx)
	if err != nil {
		return RewindResult{}, fmt.Errorf("begin rewind tx: %w", err)
	}
	defer func() { _ = tx.Rollback(ctx) }()

	scope, err := loadRewindScope(ctx, tx, sessionID, userID, keep)
	if err != nil {
		return RewindResult{}, err
	}
	result := RewindResult{SessionID: sessionID, Kept: scope.Kept}
	if scope.Noop {
		// 没有可删的：幂等返回，且**不**刷新 updated_at ——
		// 一次什么都没改的调用不该让会话在列表里跳到最前。
		return result, nil
	}

	tag, err := tx.Exec(ctx,
		`DELETE FROM messages WHERE session_id = $1 AND seq > $2`, sessionID, scope.Boundary)
	if err != nil {
		return RewindResult{}, fmt.Errorf("delete messages: %w", err)
	}
	result.Deleted = int(tag.RowsAffected())

	if len(scope.DoomedTurns) > 0 {
		// `tool_calls` 写入侧只填 turn_id（`SaveToolCall` 不写 message_id），
		// 因此这里必须按回合删 —— 按 message_id 一条也匹配不到。
		tag, err = tx.Exec(ctx,
			`DELETE FROM tool_calls WHERE session_id = $1 AND turn_id = ANY($2::text[])`,
			sessionID, scope.DoomedTurns)
		if err != nil {
			return RewindResult{}, fmt.Errorf("delete tool calls: %w", err)
		}
		result.RemovedToolCalls = int(tag.RowsAffected())

		tag, err = tx.Exec(ctx,
			`DELETE FROM turns WHERE session_id = $1 AND id = ANY($2::text[])`,
			sessionID, scope.DoomedTurns)
		if err != nil {
			return RewindResult{}, fmt.Errorf("delete turns: %w", err)
		}
		result.RemovedTurns = int(tag.RowsAffected())
	}

	// 会话折叠摘要：covered_from/covered_to 是 messages.seq 区间。只要区间越过
	// 截断点，摘要就掺进了被删的原文，必须作废 —— 否则后续压缩会继续把它当作
	// 有效上下文，被删内容经由摘要「复活」。
	if ok, err := tableExistsTx(ctx, tx, "session_folds"); err != nil {
		return RewindResult{}, err
	} else if ok {
		tag, err = tx.Exec(ctx,
			`DELETE FROM session_folds WHERE session_id = $1 AND covered_to > $2`,
			sessionID, scope.Boundary)
		if err != nil {
			return RewindResult{}, fmt.Errorf("delete stale folds: %w", err)
		}
		result.RemovedFolds = int(tag.RowsAffected())
	}

	// 内容变了才刷新 updated_at，让会话列表按最近活动重新排序。
	if _, err := tx.Exec(ctx,
		`UPDATE sessions SET updated_at = NOW() WHERE id = $1`, sessionID); err != nil {
		return RewindResult{}, fmt.Errorf("touch session: %w", err)
	}

	if err := tx.Commit(ctx); err != nil {
		return RewindResult{}, fmt.Errorf("commit rewind tx: %w", err)
	}
	// Redis 热层是跨实例缓存：不清掉的话别的副本会继续返回截断前的会话快照。
	m.evictCache(ctx, sessionID)
	return result, nil
}

// tableExistsTx 在事务内探测可选表是否存在。
//
// 与 `sessionRuntimeTables` 用 to_regclass 的理由一致：`session_folds` 由迁移
// 建立，历史库可能没有；而且事务一旦因 42P01 失败会整体 aborted，后续语句全部
// 报 "current transaction is aborted" —— 先探测才能把「老库缺表」降级成跳过。
func tableExistsTx(ctx context.Context, tx pgx.Tx, name string) (bool, error) {
	var ok bool
	if err := tx.QueryRow(ctx, `SELECT to_regclass($1) IS NOT NULL`, "public."+name).Scan(&ok); err != nil {
		return false, fmt.Errorf("probe table %s: %w", name, err)
	}
	return ok, nil
}
