package api

import (
	"regexp"
	"regexp/syntax"
	"strings"
)

// injectionPrefilter 是输入护栏的 DNF 必要条件，由原始正则 AST 自动提取。
// 仅对已 ToLower 的纯 ASCII 归一化文本启用：此时 (?i) 等价于小写字面量。
// 条件为 true 时仍按原始注入模式顺序逐条匹配，因此命中时返回的模式不变；
// 条件为 false 时任何原始模式都不可能命中。解析失败或无法提取约束时返回 nil（回退逐条匹配）。
type injectionFilter struct {
	index   int
	cond    injectionCondition
	leading string
}

type injectionPrefilter struct {
	filters []injectionFilter
}

// injectionCondition 外层 OR，内层 AND；nil/空表示 false，[][]string{{}} 表示 true。
type injectionCondition [][]string

func injectionTrue() injectionCondition  { return injectionCondition{{}} }
func injectionFalse() injectionCondition { return injectionCondition{} }

func isInjectionTrue(c injectionCondition) bool {
	for _, alt := range c {
		if len(alt) == 0 {
			return true
		}
	}
	return false
}

// lowerASCIIRegexLiterals 将模式源码中的 ASCII 大写字面量转小写（反斜杠转义原样保留）。
func lowerASCIIRegexLiterals(p string) string {
	var b strings.Builder
	b.Grow(len(p))
	escaped := false
	for i := 0; i < len(p); i++ {
		c := p[i]
		if escaped {
			b.WriteByte(c)
			escaped = false
			continue
		}
		if c == '\\' {
			b.WriteByte(c)
			escaped = true
			continue
		}
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		b.WriteByte(c)
	}
	return b.String()
}

func newInjectionPrefilter(patterns []string) *injectionPrefilter {
	filters := make([]injectionFilter, 0, len(patterns))
	for index, pattern := range patterns {
		if !strings.HasPrefix(pattern, "(?i)") {
			return nil
		}
		body := lowerASCIIRegexLiterals(strings.TrimPrefix(pattern, "(?i)"))
		parsed, err := syntax.Parse(body, syntax.Perl)
		if err != nil {
			return nil
		}
		cond := injectionConditionFor(parsed)
		if isInjectionTrue(cond) {
			return nil
		}
		if len(cond) > 0 {
			filters = append(filters, injectionFilter{
				index:   index,
				cond:    cond,
				leading: leadingLiteral(parsed),
			})
		}
	}
	if len(filters) == 0 {
		return nil
	}
	return &injectionPrefilter{filters: filters}
}

func leadingLiteral(re *syntax.Regexp) string {
	switch re.Op {
	case syntax.OpLiteral:
		if len(re.Rune) > 0 && isASCIIRunes(re.Rune) {
			return strings.ToLower(string(re.Rune))
		}
	case syntax.OpConcat:
		if len(re.Sub) > 0 {
			return leadingLiteral(re.Sub[0])
		}
	case syntax.OpCapture:
		if len(re.Sub) == 1 {
			return leadingLiteral(re.Sub[0])
		}
	}
	return ""
}

func injectionConditionMatches(cond injectionCondition, s string) bool {
	for _, alt := range cond {
		ok := true
		for _, lit := range alt {
			if !strings.Contains(s, lit) {
				ok = false
				break
			}
		}
		if ok {
			return true
		}
	}
	return false
}

// MatchString 返回 ASCII 归一化文本是否可能命中任一注入模式（必要条件，可有过近似）。
func (p *injectionPrefilter) MatchString(s string) bool {
	if !isASCIIString(s) {
		return true
	}
	for _, filter := range p.filters {
		if injectionConditionMatches(filter.cond, s) {
			return true
		}
	}
	return false
}

// DetectASCII 在跳过不可能命中的模式后按原始顺序复核，保持首个命中模式不变。
// 对固定前导字面量，先从该字面量首次出现处起匹配：之前不可能开始匹配，
// 之后仍包含所有可能起始位置，因而不改变匹配结果。
func (p *injectionPrefilter) DetectASCII(s string, patterns []*regexp.Regexp) (bool, string) {
	for _, filter := range p.filters {
		if !injectionConditionMatches(filter.cond, s) {
			continue
		}
		pattern := patterns[filter.index]
		if filter.leading != "" {
			pos := strings.Index(s, filter.leading)
			if pos < 0 {
				continue
			}
			if pattern.MatchString(s[pos:]) {
				return true, pattern.String()
			}
			continue
		}
		if pattern.MatchString(s) {
			return true, pattern.String()
		}
	}
	return false, ""
}

func injectionLiteralCondition(lit string) injectionCondition {
	if lit == "" {
		return injectionTrue()
	}
	if !isASCIIString(lit) {
		return injectionFalse()
	}
	return injectionCondition{{strings.ToLower(lit)}}
}

func injectionConcat(left, right injectionCondition) injectionCondition {
	if len(left) == 0 || len(right) == 0 {
		return injectionFalse()
	}
	if isInjectionTrue(left) {
		return right
	}
	if isInjectionTrue(right) {
		return left
	}
	merged := make([][]string, 0, len(left)*len(right))
	for _, l := range left {
		for _, r := range right {
			alt := make([]string, 0, len(l)+len(r))
			alt = append(alt, l...)
			alt = append(alt, r...)
			if len(alt) > 8 || len(merged) >= 64 {
				return injectionTrue() // 约束过宽时保守放弃预筛，不影响正确性
			}
			merged = append(merged, alt)
		}
	}
	return injectionCondition(merged)
}

func injectionAlternate(conds []injectionCondition) injectionCondition {
	merged := make(injectionCondition, 0)
	for _, cond := range conds {
		if len(cond) == 0 {
			continue
		}
		if isInjectionTrue(cond) {
			return injectionTrue()
		}
		for _, alt := range cond {
			if len(merged) >= 64 {
				return injectionTrue()
			}
			merged = append(merged, alt)
		}
	}
	return merged
}

func injectionConditionFor(re *syntax.Regexp) injectionCondition {
	switch re.Op {
	case syntax.OpLiteral:
		if !isASCIIRunes(re.Rune) {
			return injectionFalse()
		}
		return injectionLiteralCondition(string(re.Rune))
	case syntax.OpConcat:
		cond := injectionTrue()
		for _, sub := range re.Sub {
			cond = injectionConcat(cond, injectionConditionFor(sub))
			if len(cond) == 0 {
				return injectionFalse()
			}
		}
		return cond
	case syntax.OpAlternate:
		conds := make([]injectionCondition, 0, len(re.Sub))
		for _, sub := range re.Sub {
			conds = append(conds, injectionConditionFor(sub))
		}
		return injectionAlternate(conds)
	case syntax.OpCapture:
		if len(re.Sub) == 1 {
			return injectionConditionFor(re.Sub[0])
		}
		return injectionTrue()
	case syntax.OpPlus:
		if len(re.Sub) == 1 {
			return injectionConditionFor(re.Sub[0])
		}
		return injectionTrue()
	case syntax.OpRepeat:
		if re.Min > 0 && len(re.Sub) == 1 {
			return injectionConditionFor(re.Sub[0])
		}
		return injectionTrue()
	case syntax.OpStar, syntax.OpQuest:
		return injectionTrue()
	case syntax.OpNoMatch:
		return injectionFalse()
	case syntax.OpCharClass:
		// 只有字符类可能匹配 ASCII 时才允许该分支；不提取字面量约束。
		for i := 0; i+1 < len(re.Rune); i += 2 {
			if re.Rune[i] < 0x80 {
				return injectionTrue()
			}
		}
		return injectionFalse()
	default:
		// AnyChar / 锚点 / EmptyMatch / WordBoundary 等不产生字面量约束，保守视为 true。
		return injectionTrue()
	}
}

func isASCIIRunes(runes []rune) bool {
	for _, r := range runes {
		if r >= 0x80 {
			return false
		}
	}
	return true
}
