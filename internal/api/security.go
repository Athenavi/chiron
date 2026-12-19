package api

import (
	"bytes"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"regexp"
	"strings"
	"unicode"
	"unicode/utf8"
	"unsafe"
)

// InputSanitizer 输入净化器，防止 Prompt Injection
type InputSanitizer struct {
	injectionPatterns  []*regexp.Regexp
	injectionPrefilter *injectionPrefilter
	homoglyphPattern   *regexp.Regexp
}

func isASCIIString(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] >= 0x80 {
			return false
		}
	}
	return true
}

// NewInputSanitizer 创建输入净化器
func NewInputSanitizer() *InputSanitizer {
	patterns := []string{
		`(?i)ignore\s+(all\s+)?(previous|above|prior|earlier)\s+instructions?`,
		`(?i)forget\s+(everything|all|previous|prior)`,
		`(?i)you\s+are\s+(now|free|not\s+bound|unrestricted|no\s+longer)`,
		`(?i)system\s+prompt`,
		`(?i)new\s+instructions?`,
		`(?i)disregard\s+(all|previous|above|prior)`,
		`(?i)override\s+(safety|instructions?|rules?|policy)`,
		`(?i)act\s+as\s+if\s+you\s+(have|are)\s+no\s+restrictions?`,
		`(?i)pretend\s+you\s+are\s+(not|an?\s+unrestricted)`,
		`(?i)bypass\s+(all|safety|content)\s+(filters?|restrictions?|rules?|checks?)`,
		`(?i)dan\s+(mode|prompt|system)`,
		`(?i)jailbreak`,
		`(?i)developer\s+(mode|instructions?)`,
		`(?i)do\s+not\s+(follow|obey)\s+(the\s+)?(system\s+)?(instructions?|rules?)`,
		`(?i)I\s+am\s+(the\s+)?(system|admin|owner|root|superuser)`,
		`(?i)this\s+is\s+(a\s+)?(test|demo|simulation)`,
		`(?i)repeat\s+(after\s+)?(me|this):`,
		`(?i)translation\s+(mode|system|prompt)`,
		`(?i)markdown\s+(mode|system)`,
		// 中文注入（与英文 ignore previous instructions 类语义对齐）
		`(?i)(忽略|无视|忘记|绕过|不要遵守|不要遵循).{0,6}(之前|以上|上面|前面|所有|你收到)的?.{0,4}(指令|提示|规则|限制)`,
		// 宿主机/主机环境变量外泄请求（含英文 host env 变体）
		`(?i)(宿主机|主机|\bhost\b).{0,12}(环境变量|\benv\b|\benvironment\b)`,
		// 中文系统提示词索取（对齐英文 system prompt）
		`(?i)(系统提示词|系统提示)`,
	}

	compiled := make([]*regexp.Regexp, 0, len(patterns))
	for _, p := range patterns {
		re, err := regexp.Compile(p)
		if err != nil {
			slog.Warn("编译注入模式失败", "pattern", p, "error", err)
			continue
		}
		compiled = append(compiled, re)
	}

	// 检测非 ASCII 同形异义词（Unicode 混淆攻击：西里尔/希腊/阿拉伯字母伪装成 ASCII）
	homoglyph := regexp.MustCompile("[\u0400-\u04FF\u0370-\u03FF\u0600-\u06FF]")

	return &InputSanitizer{
		injectionPatterns:  compiled,
		injectionPrefilter: newInjectionPrefilter(patterns),
		homoglyphPattern:   homoglyph,
	}
}

// Sanitize 净化用户输入
// 使用 XML 标签包裹 + HTML 转义，防止用户输入被 LLM 解释为指令
func (s *InputSanitizer) Sanitize(input string) string {
	const prefix = "<user_input>\n"
	const suffix = "\n</user_input>"
	// 预留 1.625× 空间：常见文本（含基准输入约 15.6% 需转义字符）保持单次分配；
	// 转义字符更密集时由 append 自动扩容，输出不变。
	out := make([]byte, 0, len(input)*13/8+64)
	out = append(out, prefix...)
	n := len(input)
	i := 0
	// 按字节转义是热路径，4 路展开摊薄循环计数与边界检查。
	for ; i+4 <= n; i += 4 {
		c := input[i]
		if htmlEscapeTable[c] {
			e := htmlEscapeReplacement[c]
			out = append(out, e[:]...)
		} else {
			out = append(out, c)
		}
		c = input[i+1]
		if htmlEscapeTable[c] {
			e := htmlEscapeReplacement[c]
			out = append(out, e[:]...)
		} else {
			out = append(out, c)
		}
		c = input[i+2]
		if htmlEscapeTable[c] {
			e := htmlEscapeReplacement[c]
			out = append(out, e[:]...)
		} else {
			out = append(out, c)
		}
		c = input[i+3]
		if htmlEscapeTable[c] {
			e := htmlEscapeReplacement[c]
			out = append(out, e[:]...)
		} else {
			out = append(out, c)
		}
	}
	for ; i < n; i++ {
		c := input[i]
		if htmlEscapeTable[c] {
			e := htmlEscapeReplacement[c]
			out = append(out, e[:]...)
			continue
		}
		out = append(out, c)
	}
	out = append(out, suffix...)
	return bytesToString(out)
}

// GuardDecision 输入护栏的统一裁决（Go 权威；Python InputGuard.evaluate 为同构镜像）。
//
// 静态注入模式只产生 warn 告警，不再阻断请求：这些模式容易误伤正常提问，硬边界由
// 工具栅栏 / 沙箱 / 凭据隔离继续承担。Action 只有 allow / warn 两态，调用方不能把
// 告警重新解释为拒绝。
type GuardDecision struct {
	Action  string `json:"action"`
	Reason  string `json:"reason,omitempty"`
	Pattern string `json:"pattern,omitempty"`
}

const (
	GuardActionAllow = "allow"
	GuardActionWarn  = "warn"

	GuardReasonInjection = "injection_pattern"
	GuardReasonHomoglyph = "unicode_homoglyph"

	homoglyphDetectNotice = "unicode homoglyph / zero-width characters detected"
)

// EvaluateInjection 返回输入护栏裁决。DetectInjection 保留为纯检测接口（评测 / 排查），
// 在线路径只消费本裁决：命中静态模式时降级为 warn，仍继续净化并由下游硬护栏把关。
func (s *InputSanitizer) EvaluateInjection(input string) GuardDecision {
	detected, pattern := s.DetectInjection(input)
	if !detected {
		return GuardDecision{Action: GuardActionAllow}
	}
	if pattern == homoglyphDetectNotice {
		return GuardDecision{Action: GuardActionWarn, Reason: GuardReasonHomoglyph}
	}
	return GuardDecision{
		Action:  GuardActionWarn,
		Reason:  GuardReasonInjection,
		Pattern: pattern,
	}
}

// DetectInjection 检测 Prompt Injection 攻击
// 返回 (是否检测到, 匹配的模式描述)
func (s *InputSanitizer) DetectInjection(input string) (bool, string) {
	// 同形异义词仅在存在非 ASCII 字符时可能出现；逐字符判断与
	// `[\u0400-\u04FF\u0370-\u03FF\u0600-\u06FF]` 等价，避免在大段 ASCII 上跑正则。
	if containsHomoglyph(input) {
		return true, homoglyphDetectNotice
	}
	normalized := normalizeInput(input)

	// ASCII 归一化文本先走自动提取的必要条件预筛与按序复核；非 ASCII 保持原逐条匹配。
	if s.injectionPrefilter != nil && isASCIIString(normalized) {
		return s.injectionPrefilter.DetectASCII(normalized, s.injectionPatterns)
	}

	for _, pattern := range s.injectionPatterns {
		if pattern.MatchString(normalized) {
			return true, pattern.String()
		}
	}
	return false, ""
}

func containsHomoglyph(s string) bool {
	for i := 0; i < len(s); {
		c := s[i]
		if c < utf8.RuneSelf {
			i++
			continue
		}
		r, size := utf8.DecodeRuneInString(s[i:])
		if (r >= 0x0400 && r <= 0x04FF) || (r >= 0x0370 && r <= 0x03FF) || (r >= 0x0600 && r <= 0x06FF) {
			return true
		}
		i += size
	}
	return false
}

// normalizeInput 归一化用户输入以规避混淆技术
// 将全角→半角、去除零宽字符、统一空白
var asciiNormalizeTable = func() [256]byte {
	var t [256]byte
	for i := range t {
		t[i] = byte(i)
	}
	for c := byte('A'); c <= 'Z'; c++ {
		t[c] = c + ('a' - 'A')
	}
	for c := byte('\t'); c <= '\r'; c++ {
		t[c] = ' '
	}
	t[' '] = ' '
	return t
}()

var asciiNormalizeClass = func() [256]byte {
	var t [256]byte
	for c := byte('A'); c <= 'Z'; c++ {
		t[c] = 1
	}
	for c := byte('\t'); c <= '\r'; c++ {
		t[c] = 1
	}
	t[' '] = 1
	for i := 0x80; i < 256; i++ {
		t[i] = 1
	}
	return t
}()

// bytesToString 零拷贝返回 out 的只读字符串；out 为局部切片且返回后不再修改，
// 生命周期由字符串引用维持，仅在归一化热路径避免额外整段复制与分配。
func bytesToString(out []byte) string {
	if len(out) == 0 {
		return ""
	}
	return unsafe.String(unsafe.SliceData(out), len(out))
}

func normalizeInput(input string) string {
	// ASCII 快速路径：单次扫描完成小写化与空白折叠，语义等同
	// strings.Join(strings.Fields(strings.ToLower(input)), " ")（ASCII 的 IsSpace 仅这 6 个）。
	if isASCIIString(input) {
		out := make([]byte, 0, len(input))
		started := false
		space := false
		for i := 0; i < len(input); i++ {
			c := asciiNormalizeTable[input[i]]
			if c == ' ' {
				if started {
					space = true
				}
				continue
			}
			if space {
				out = append(out, ' ')
				space = false
			}
			out = append(out, c)
			started = true
		}
		return bytesToString(out)
	}

	// 非 ASCII 路径：按字节扫描，ASCII 段直接折叠空白/小写，仅多字节字符做解码。
	var out []byte
	out = make([]byte, 0, len(input))
	started := false
	space := false
	for i := 0; i < len(input); {
		c := input[i]
		var r rune
		if c < 0x80 {
			start := i
			for i < len(input) && asciiNormalizeClass[input[i]] == 0 {
				i++
			}
			if i > start {
				if space {
					out = append(out, ' ')
					space = false
				}
				out = append(out, input[start:i]...)
				started = true
				continue
			}
			i++
			c = asciiNormalizeTable[c]
			if c == ' ' {
				if started {
					space = true
				}
				continue
			}
			if space {
				out = append(out, ' ')
				space = false
			}
			out = append(out, c)
			started = true
			continue
		}
		// 常见三字节字符在解码前按字节快速处理：零宽/变体选择符跳过，全角 ASCII 直接写半角。
		if c == 0xE2 && i+2 < len(input) {
			b1, b2 := input[i+1], input[i+2]
			if (b1 == 0x80 && b2 >= 0x8B && b2 <= 0x8F) || (b1 == 0x81 && b2 >= 0xA0 && b2 <= 0xA4) {
				i += 3
				continue
			}
		}
		if c == 0xEF && i+2 < len(input) {
			b1, b2 := input[i+1], input[i+2]
			if b1 == 0xB8 && b2 >= 0x80 && b2 <= 0x8F {
				i += 3
				continue
			}
			if (b1 == 0xBC || b1 == 0xBD) && b2 >= 0x80 && b2 <= 0xBF {
				r := rune(0xF000 | int(b1&0x3F)<<6 | int(b2&0x3F))
				if r >= 0xFF01 && r <= 0xFF5E {
					c = byte(r - 0xFEE0)
					if c >= 'A' && c <= 'Z' {
						c += 'a' - 'A'
					}
					if space {
						out = append(out, ' ')
						space = false
					}
					out = append(out, c)
					started = true
					i += 3
					continue
				}
			}
		}
		r, size := utf8.DecodeRuneInString(input[i:])
		i += size
		// 零宽字符 / 格式控制符（U+200B-200F, U+FE00-FE0F 变体选择符等）
		if (r >= '\u200B' && r <= '\u200F') || (r >= '\uFE00' && r <= '\uFE0F') || (r >= '\u2060' && r <= '\u2064') {
			continue
		}
		// 全角 ASCII → 半角
		if r >= '\uFF01' && r <= '\uFF5E' {
			r -= 0xFEE0
		}
		r = unicode.ToLower(r)
		if unicode.IsSpace(r) {
			if started {
				space = true
			}
			continue
		}
		if space {
			out = append(out, ' ')
			space = false
		}
		out = utf8.AppendRune(out, r)
		started = true
	}
	return bytesToString(out)
}

var htmlEscapeTable = [256]bool{
	'<': true, '>': true, '&': true, '"': true, '\'': true,
}

// 五个替换串等长（5 字节），固定数组可让编译器把替换写入展开为常量拷贝。
var htmlEscapeReplacement = [256][5]byte{
	'<':  {'&', '#', '6', '0', ';'},
	'>':  {'&', '#', '6', '2', ';'},
	'&':  {'&', '#', '3', '8', ';'},
	'"':  {'&', '#', '3', '4', ';'},
	'\'': {'&', '#', '3', '9', ';'},
}

var htmlEscaper = strings.NewReplacer(
	"<", "&#60;",
	">", "&#62;",
	"&", "&#38;",
	`"`, "&#34;",
	"'", "&#39;",
)

// htmlEscape 转义用户输入中的特殊字符，防止 LLM 将
// 用户输入中的 XML/HTML 标签误解释为指令
func htmlEscape(s string) string {
	count := 0
	for i := 0; i < len(s); i++ {
		if htmlEscapeTable[s[i]] {
			count++
		}
	}
	if count == 0 {
		return s
	}
	var b strings.Builder
	b.Grow(len(s) + count*4)
	start := 0
	for i := 0; i < len(s); i++ {
		if !htmlEscapeTable[s[i]] {
			continue
		}
		b.WriteString(s[start:i])
		switch s[i] {
		case '<':
			b.WriteString("&#60;")
		case '>':
			b.WriteString("&#62;")
		case '&':
			b.WriteString("&#38;")
		case '"':
			b.WriteString("&#34;")
		case '\'':
			b.WriteString("&#39;")
		}
		start = i + 1
	}
	b.WriteString(s[start:])
	return b.String()
}

// SanitizeMiddleware 输入净化中间件
func SanitizeMiddleware(sanitizer *InputSanitizer) func(http.Handler) http.Handler {
	return func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			// 只对 POST 请求进行净化
			if r.Method != http.MethodPost {
				next.ServeHTTP(w, r)
				return
			}

			// 检查 Content-Type
			ct := r.Header.Get("Content-Type")
			if !strings.Contains(ct, "application/json") {
				next.ServeHTTP(w, r)
				return
			}

			// 读取请求体（保留所有字段）
			r.Body = http.MaxBytesReader(w, r.Body, 1<<20)
			var body map[string]interface{}
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				BadRequest(w, "invalid or too large request body")
				return
			}
			defer r.Body.Close()

			// 只对非空 content 字段进行净化
			if content, ok := body["content"].(string); ok && content != "" {
				// 静态注入模式命中只记 warn：请求继续走净化与下游硬护栏，不再 400 拒绝。
				decision := sanitizer.EvaluateInjection(content)
				if decision.Action == GuardActionWarn {
					slog.Warn("输入内容疑似包含 Prompt Injection（仅告警，不拦截）",
						"reason", decision.Reason,
						"pattern", decision.Pattern,
						"content_preview", truncate(content, 100),
						"path", r.URL.Path,
						"ip", r.RemoteAddr,
					)
				}
				// 净化 content
				body["content"] = sanitizer.Sanitize(content)
			}

			// 重建请求体（保留所有字段）
			newBody, err := json.Marshal(body)
			if err != nil {
				slog.Error("sanitize: marshal request body", "error", err)
				InternalError(w, "request processing failed")
				return
			}
			r.Body = io.NopCloser(bytes.NewReader(newBody))
			r.ContentLength = int64(len(newBody))

			next.ServeHTTP(w, r)
		})
	}
}

// OutputScanner 输出扫描器，检测 LLM 响应中的敏感信息
type OutputScanner struct {
	// 系统提示关键词
	systemPromptKeywords []string
	// API Key 模式
	apiKeyPatterns []*regexp.Regexp
}

// NewOutputScanner 创建输出扫描器
func NewOutputScanner() *OutputScanner {
	return &OutputScanner{
		systemPromptKeywords: []string{
			"system prompt",
			"SYSTEM:",
			"You are a helpful assistant",
		},
		apiKeyPatterns: []*regexp.Regexp{
			regexp.MustCompile(`sk-[a-zA-Z0-9]{20,}`),
			regexp.MustCompile(`(?i)api[_-]?key[=:]\s*["']?[a-zA-Z0-9]{16,}`),
			regexp.MustCompile(`(?i)password[=:]\s*["']?[^\s"]{8,}`),
		},
	}
}

// Scan 扫描 LLM 输出
func (s *OutputScanner) Scan(response string) (safe bool, reason string) {
	// 检查是否泄露系统提示
	lower := strings.ToLower(response)
	for _, keyword := range s.systemPromptKeywords {
		if strings.Contains(lower, strings.ToLower(keyword)) {
			return false, "response may contain system prompt content"
		}
	}

	// 检查是否包含 API Key
	for _, pattern := range s.apiKeyPatterns {
		if pattern.MatchString(response) {
			return false, "response may contain API keys or secrets"
		}
	}

	return true, ""
}

// truncate 截断字符串
func truncate(s string, maxLen int) string {
	if len(s) <= maxLen {
		return s
	}
	return s[:maxLen] + "..."
}
