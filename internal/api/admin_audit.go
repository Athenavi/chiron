package api

import (
	"encoding/csv"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

// admin_audit.go —— 操作审计的读取面（列表 + CSV 导出）。
//
// 审计此前只有**写入链路**（middleware 异步写 Redis Stream → audit_sink 批量落
// audit_logs），没有读接口也没有管理台页面：出事时运维只能去翻库。这里补上
// "按租户分页查询 + 过滤 + 导出"，权限沿用 `audit:read`（owner / 租户 admin）。
//
// 不做跨租户聚合：审计可能包含用户与资源标识，跨租户读会让一个租户 admin
// 看到别家的操作面。平台级汇总若要做，应单列 owner-only 端点。

const (
	auditDefaultPerPage = 20
	auditMaxPerPage     = 100
)

// 审计 CSV 导出的硬上限。
//
// 旧实现把 `LIMIT 50000` 写死在 SQL 里：超过 5 万行的租户拿到的是一份**看起来
// 完整、实际少了后续记录**的 CSV，而响应头、文件名、日志里都没有任何提示 ——
// 合规场景下这比直接报错危险得多（导出者会据此认为"这就是全部审计"）。
//
// 现在先做一次**有界**预检（`SELECT COUNT(*) FROM (... LIMIT 上限+1)`，见下方
// 导出实现）：超限直接 413 并给出实际行数与上限，让调用方用 from/to 缩小时间窗
// 分批导；只有确知在限内才开始写 CSV。
const (
	auditExportMaxRows = 50000
	// auditExportFlushEvery 控制 CSV 缓冲落盘频率。rows 本身是流式的，但
	// encoding/csv 的 Writer 内部有 bufio，长时间不 Flush 会让未写出的内容
	// 堆在内存里，也看不到中途的连接失败。
	auditExportFlushEvery = 500
)

// auditExportOversize 判断本次导出是否超限。抽成纯函数以便单测 —— 上限判断
// 一旦写错（比如用 >= 而不是 >），边界租户就会被无声拒绝或无声截断。
func auditExportOversize(total int64) bool {
	return total > auditExportMaxRows
}

type auditLogRow struct {
	ID           string          `json:"id"`
	UserID       string          `json:"user_id,omitempty"`
	Action       string          `json:"action,omitempty"`
	ResourceType string          `json:"resource_type,omitempty"`
	ResourceID   string          `json:"resource_id,omitempty"`
	Details      json.RawMessage `json:"details,omitempty"`
	IPAddress    string          `json:"ip_address,omitempty"`
	CreatedAt    time.Time       `json:"created_at"`
}

// auditFilters 收集过滤条件并拼出 WHERE 子句；args 从 $2 开始（$1 固定是租户）。
type auditFilters struct {
	where string
	args  []any
}

func parseAuditFilters(r *http.Request, tenantID int16) auditFilters {
	f := auditFilters{where: "tenant_id = $1", args: []any{int(tenantID)}}
	q := r.URL.Query()
	addEq := func(column, value string) {
		if value == "" {
			return
		}
		f.args = append(f.args, value)
		f.where += fmt.Sprintf(" AND %s = $%d", column, len(f.args))
	}
	addEq("action", strings.TrimSpace(q.Get("action")))
	addEq("user_id", strings.TrimSpace(q.Get("user_id")))
	addEq("resource_type", strings.TrimSpace(q.Get("resource_type")))

	if from, ok := parseAuditTime(q.Get("from")); ok {
		f.args = append(f.args, from)
		f.where += fmt.Sprintf(" AND created_at >= $%d", len(f.args))
	}
	if to, ok := parseAuditTime(q.Get("to")); ok {
		f.args = append(f.args, to)
		f.where += fmt.Sprintf(" AND created_at <= $%d", len(f.args))
	}
	return f
}

// parseAuditTime 接受 RFC3339 或纯日期（按 UTC 当天 00:00）。
func parseAuditTime(raw string) (time.Time, bool) {
	value := strings.TrimSpace(raw)
	if value == "" {
		return time.Time{}, false
	}
	if t, err := time.Parse(time.RFC3339, value); err == nil {
		return t, true
	}
	if t, err := time.Parse("2006-01-02", value); err == nil {
		return t, true
	}
	return time.Time{}, false
}

func auditPagination(r *http.Request) (page, perPage int) {
	page = 1
	if v, err := strconv.Atoi(strings.TrimSpace(r.URL.Query().Get("page"))); err == nil && v > 0 {
		page = v
	}
	perPage = auditDefaultPerPage
	if v, err := strconv.Atoi(strings.TrimSpace(r.URL.Query().Get("per_page"))); err == nil && v > 0 {
		perPage = v
	}
	if perPage > auditMaxPerPage {
		perPage = auditMaxPerPage
	}
	return page, perPage
}

// ListAuditLogs GET /v1/admin/audit-logs
func (h *AdminHandler) ListAuditLogs(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if db.GlobalDBManager == nil {
		ServiceUnavailable(w, "audit store unavailable")
		return
	}

	page, perPage := auditPagination(r)
	filters := parseAuditFilters(r, claims.TenantID)

	var total int64
	if err := db.GlobalDBManager.QueryRow(r.Context(),
		"SELECT COUNT(*) FROM audit_logs WHERE "+filters.where, filters.args...,
	).Scan(&total); err != nil {
		slog.Warn("audit list: count failed", "tenant", claims.TenantID, "error", err)
		InternalError(w, "audit query failed")
		return
	}

	listArgs := append(append([]any{}, filters.args...), perPage, (page-1)*perPage)
	query := "SELECT id, COALESCE(user_id, ''), COALESCE(action, ''), " +
		"COALESCE(resource_type, ''), COALESCE(resource_id, ''), details, " +
		"COALESCE(ip_address, ''), COALESCE(created_at, now()) FROM audit_logs WHERE " + filters.where +
		fmt.Sprintf(" ORDER BY created_at DESC LIMIT $%d OFFSET $%d", len(filters.args)+1, len(filters.args)+2)

	rows, err := db.GlobalDBManager.Query(r.Context(), query, listArgs...)
	if err != nil {
		slog.Warn("audit list: query failed", "tenant", claims.TenantID, "error", err)
		InternalError(w, "audit query failed")
		return
	}
	defer rows.Close()

	items := make([]auditLogRow, 0, perPage)
	for rows.Next() {
		var row auditLogRow
		var details []byte
		if err := rows.Scan(&row.ID, &row.UserID, &row.Action, &row.ResourceType,
			&row.ResourceID, &details, &row.IPAddress, &row.CreatedAt); err != nil {
			slog.Warn("audit list: scan failed", "error", err)
			InternalError(w, "audit query failed")
			return
		}
		if len(details) > 0 {
			row.Details = json.RawMessage(details)
		}
		items = append(items, row)
	}
	if err := rows.Err(); err != nil {
		slog.Warn("audit list: rows error", "error", err)
		InternalError(w, "audit query failed")
		return
	}

	OK(w, map[string]interface{}{
		"items":    items,
		"total":    total,
		"page":     page,
		"per_page": perPage,
	})
}

// ExportAuditLogs GET /v1/admin/audit-logs/export.csv
func (h *AdminHandler) ExportAuditLogs(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if db.GlobalDBManager == nil {
		ServiceUnavailable(w, "audit store unavailable")
		return
	}

	ctx := r.Context()
	filters := parseAuditFilters(r, claims.TenantID)

	// 预检：总数在限内才写 CSV。检查在写任何响应头之前完成，因此超限可以
	// 正常返回 413 而不是"200 + 残缺内容"。
	//
	// 用 `SELECT COUNT(*) FROM (... LIMIT max+1)` 而不是裸 COUNT：审计表按时间
	// 只增不减，裸 COUNT 在百万行租户上就是一次全表扫，而这里只需要回答
	// "是否超过 5 万行" —— 子查询跑到第 50001 行就停。
	var total int64
	if err := db.GlobalDBManager.QueryRow(ctx,
		fmt.Sprintf("SELECT COUNT(*) FROM (SELECT 1 FROM audit_logs WHERE %s LIMIT %d) t",
			filters.where, auditExportMaxRows+1), filters.args...,
	).Scan(&total); err != nil {
		slog.Warn("audit export: count failed", "tenant", claims.TenantID, "error", err)
		InternalError(w, "audit query failed")
		return
	}
	if auditExportOversize(total) {
		slog.Warn("audit export refused: over limit",
			"tenant", claims.TenantID, "rows", total, "max_rows", auditExportMaxRows)
		JSONWithCode(w, http.StatusRequestEntityTooLarge, CodeInvalidRequest, map[string]interface{}{
			"rows": total, "max_rows": auditExportMaxRows,
		}, "audit export exceeds limits; narrow the window with from/to and export in batches")
		return
	}

	query := "SELECT id, COALESCE(user_id, ''), COALESCE(action, ''), " +
		"COALESCE(resource_type, ''), COALESCE(resource_id, ''), details, " +
		"COALESCE(ip_address, ''), COALESCE(created_at, now()) FROM audit_logs WHERE " + filters.where +
		fmt.Sprintf(" ORDER BY created_at DESC, id DESC LIMIT %d", auditExportMaxRows)

	rows, err := db.GlobalDBManager.Query(ctx, query, filters.args...)
	if err != nil {
		slog.Warn("audit export: query failed", "tenant", claims.TenantID, "error", err)
		InternalError(w, "audit query failed")
		return
	}
	defer rows.Close()

	w.Header().Set("Content-Type", "text/csv; charset=utf-8")
	w.Header().Set("Content-Disposition",
		`attachment; filename="chiron-audit-`+time.Now().UTC().Format("20060102")+`.csv"`)
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusOK)
	// Excel 识别 UTF-8 需要 BOM，否则中文列名会变乱码。
	_, _ = w.Write([]byte{0xEF, 0xBB, 0xBF})

	writer := csv.NewWriter(w)
	_ = writer.Write([]string{
		"created_at", "user_id", "action", "resource_type", "resource_id", "ip_address", "details",
	})
	written := 0
	for rows.Next() {
		var (
			id, userID, action, resourceType, resourceID, ip string
			details                                          []byte
			createdAt                                        time.Time
		)
		if err := rows.Scan(&id, &userID, &action, &resourceType, &resourceID,
			&details, &ip, &createdAt); err != nil {
			slog.Warn("audit export: scan failed", "error", err)
			break
		}
		_ = writer.Write([]string{
			createdAt.UTC().Format(time.RFC3339),
			userID, action, resourceType, resourceID, ip, string(details),
		})
		written++
		// 定期落盘：把已生成的行尽快交给客户端，同时尽早暴露连接中断。
		if written%auditExportFlushEvery == 0 {
			writer.Flush()
			if err := writer.Error(); err != nil {
				slog.Warn("audit export: client went away", "written", written, "error", err)
				return
			}
		}
	}
	writer.Flush()
	if err := writer.Error(); err != nil {
		slog.Warn("audit export: csv write failed", "error", err)
	}
}
