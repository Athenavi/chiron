//! 上下文预算与压缩（在每次模型请求前应用）。
//!
//! [`ContextPolicy`] 的默认值全部为“不限额”，[`apply_context_policy`] 会原样返回输入，
//! 因此默认配置不改变既有回合行为。设置限额后按以下确定性顺序压缩：
//!
//! 1. 超过 `max_tool_result_bytes` 的工具结果被截断，并附加明确的截断标记；
//! 2. `keep_recent_turns` 之前的旧轮次整体删除；总量仍超预算时，再从最旧的未保护轮次
//!    开始逐个删除；
//! 3. 保护内容仍超预算时，继续缩短工具结果（消息本身与调用配对保留，附截断标记）；
//! 4. 仍超预算时，[`ContextOverflowBehavior::Fail`] 让运行时在调用 Provider 前以
//!    `context_budget_exceeded` 失败；[`ContextOverflowBehavior::Send`] 允许超限发送并在
//!    [`ContextStats::over_budget`] 中标记。
//!
//! 任何策略下都不会违反的不变量：
//! - 系统消息（调用方给出的系统指令）永不删除、永不改写；
//! - 当前轮（最后一条用户消息及其后的助手/工具消息）永不删除；最近
//!   `keep_recent_turns` 轮是保留下限，不因预算被删；
//! - 带 `tool_calls` 的助手消息与它的全部工具结果是不可拆分的原子，只能一起保留或
//!   一起删除（跨轮次配对的异常历史会被钉住不删，而不是拆开）；
//! - 摘要占位由运行时生成，只含计数与固定说明，不回显任何被删的用户/工具内容，也
//!   不会被当成调用方系统指令；配置了总预算时，只有放得下才会插入（不会为了占位反
//!   而破坏预算或导致多删旧轮次）。
//!
//! 字节估算完全确定（[`estimated_context_bytes`]）：每条消息按固定角色开销加上
//! 文本/工具调用 id、名字、参数的长度计算。token 预算只是按
//! [`config::CONTEXT_BYTES_PER_ESTIMATED_TOKEN`] 从字节换算出的上限，不调用分词器，
//! 也不把估算值当成 Provider 返回的真实 token 用量。

use std::collections::BTreeSet;

use crate::approval::truncate_utf8_to;
use crate::config;
use crate::provider::ProviderMessage;

/// 压缩后保护内容仍超出预算时的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextOverflowBehavior {
    /// 在调用 Provider 之前安全失败（稳定错误码 `context_budget_exceeded`）。
    #[default]
    Fail,
    /// 继续发送超预算请求，并在统计与 `compaction` 事件中标记 `over_budget`。
    Send,
}

/// 单回合的上下文预算策略。
///
/// 默认（[`ContextPolicy::default`]）不限额、不压缩，与引入本策略之前的行为一致。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ContextPolicy {
    /// 请求消息的确定性字节估算上限；`None` 表示不按总字节限制。
    pub max_total_bytes: Option<usize>,
    /// 估算 token 上限；按 [`config::CONTEXT_BYTES_PER_ESTIMATED_TOKEN`] 换算为字节后
    /// 与 `max_total_bytes` 取较小值。它只是字节估算，不是真实 token 计数。
    pub max_estimated_tokens: Option<u64>,
    /// 单条工具结果正文的字节上限；超出时截断并附加截断标记。`None` 表示不限制。
    pub max_tool_result_bytes: Option<usize>,
    /// 保留最近 N 轮（以用户消息划分轮次，含当前轮）；`None` 表示不按轮数删除。
    /// `Some(0)` 与 `Some(1)` 等价：至少保留当前轮。
    pub keep_recent_turns: Option<usize>,
    /// 删除旧消息时是否插入一条运行时生成的摘要占位系统消息（只含计数，不含原文；
    /// 配置了总预算时仅在剩余预算放得下才插入）。
    pub summary_placeholder: bool,
    /// 保护内容仍超预算时的行为。
    pub overflow_behavior: ContextOverflowBehavior,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            max_total_bytes: None,
            max_estimated_tokens: None,
            max_tool_result_bytes: None,
            keep_recent_turns: None,
            summary_placeholder: true,
            overflow_behavior: ContextOverflowBehavior::Fail,
        }
    }
}

impl ContextPolicy {
    /// 设置确定性字节总预算（请求消息估算值）。
    pub fn with_max_total_bytes(mut self, max_total_bytes: usize) -> Self {
        self.max_total_bytes = Some(max_total_bytes);
        self
    }

    /// 设置估算 token 上限（按固定字节/ token 比换算为字节预算）。
    pub fn with_max_estimated_tokens(mut self, max_estimated_tokens: u64) -> Self {
        self.max_estimated_tokens = Some(max_estimated_tokens);
        self
    }

    /// 设置单条工具结果正文的字节上限。
    pub fn with_max_tool_result_bytes(mut self, max_tool_result_bytes: usize) -> Self {
        self.max_tool_result_bytes = Some(max_tool_result_bytes);
        self
    }

    /// 设置保留最近多少轮（含当前轮）。
    pub fn with_keep_recent_turns(mut self, keep_recent_turns: usize) -> Self {
        self.keep_recent_turns = Some(keep_recent_turns);
        self
    }

    /// 设置是否在删除旧消息时插入摘要占位。
    pub fn with_summary_placeholder(mut self, enabled: bool) -> Self {
        self.summary_placeholder = enabled;
        self
    }

    /// 设置保护内容仍超预算时的行为。
    pub fn with_overflow_behavior(mut self, overflow_behavior: ContextOverflowBehavior) -> Self {
        self.overflow_behavior = overflow_behavior;
        self
    }

    /// 生效的字节总预算：`max_total_bytes` 与由 `max_estimated_tokens` 换算出的字节数
    /// 取较小值；两者都未设置时为 `None`。
    pub fn effective_budget_bytes(&self) -> Option<usize> {
        let from_bytes = self.max_total_bytes;
        let from_tokens = self.max_estimated_tokens.map(|tokens| {
            usize::try_from(tokens)
                .unwrap_or(usize::MAX)
                .saturating_mul(config::CONTEXT_BYTES_PER_ESTIMATED_TOKEN)
        });
        match (from_bytes, from_tokens) {
            (Some(bytes), Some(tokens_bytes)) => Some(bytes.min(tokens_bytes)),
            (bytes, token_bytes) => bytes.or(token_bytes),
        }
    }

    /// 是否设置了任何会改动请求内容的限额。
    pub fn has_limits(&self) -> bool {
        self.max_total_bytes.is_some()
            || self.max_estimated_tokens.is_some()
            || self.max_tool_result_bytes.is_some()
            || self.keep_recent_turns.is_some()
    }
}

/// 上下文预算的累计统计（可按回合累加，也可作为单次请求的计划结果）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContextStats {
    /// 组装过的模型请求次数（含被 `Fail` 策略拦下的那一次）。
    pub requests: usize,
    /// 所有请求应用策略前的消息条数之和。
    pub messages_before: usize,
    /// 所有请求应用策略后的消息条数之和（含新增的摘要占位）。
    pub messages_after: usize,
    /// 被删除的原始消息条数之和。
    pub messages_dropped: usize,
    /// 正文被截断的保留工具结果条数之和（每条结果只计一次，即使被多次缩短）。
    pub tool_results_truncated: usize,
    /// 新增的摘要占位条数之和。
    pub summaries_added: usize,
    /// 应用策略前的确定性字节估算之和。
    pub bytes_before: usize,
    /// 应用策略后的确定性字节估算之和。
    pub bytes_after: usize,
    /// 生效的字节总预算（没有总预算时为 `None`）。
    pub budget_bytes: Option<usize>,
    /// 是否至少有一次请求在保护内容不动的前提下仍超出预算。
    pub over_budget: bool,
}

impl ContextStats {
    /// 把另一次请求（或另一个统计对象）的计数并入本对象。
    pub fn accumulate(&mut self, other: &ContextStats) {
        self.requests = self.requests.saturating_add(other.requests);
        self.messages_before = self.messages_before.saturating_add(other.messages_before);
        self.messages_after = self.messages_after.saturating_add(other.messages_after);
        self.messages_dropped = self.messages_dropped.saturating_add(other.messages_dropped);
        self.tool_results_truncated = self
            .tool_results_truncated
            .saturating_add(other.tool_results_truncated);
        self.summaries_added = self.summaries_added.saturating_add(other.summaries_added);
        self.bytes_before = self.bytes_before.saturating_add(other.bytes_before);
        self.bytes_after = self.bytes_after.saturating_add(other.bytes_after);
        self.budget_bytes = other.budget_bytes.or(self.budget_bytes);
        self.over_budget |= other.over_budget;
    }
}

/// 一次模型请求的上下文计划结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ContextPlan {
    /// 实际发给 Provider 的消息（输入消息的压缩副本；不修改调用方的历史）。
    pub messages: Vec<ProviderMessage>,
    /// 本次请求的统计（`requests == 1`）。
    pub stats: ContextStats,
}

/// 按固定规则估算一条消息的字节数：固定角色开销 + 文本/调用 id/工具名/参数字节数。
pub fn estimated_message_bytes(message: &ProviderMessage) -> usize {
    let framing = config::CONTEXT_MESSAGE_FRAMING_BYTES;
    match message {
        ProviderMessage::System(content) | ProviderMessage::User(content) => {
            framing.saturating_add(content.len())
        }
        ProviderMessage::Assistant {
            content,
            tool_calls,
        } => tool_calls
            .iter()
            .fold(framing.saturating_add(content.len()), |total, call| {
                total
                    .saturating_add(call.id.len())
                    .saturating_add(call.name.len())
                    .saturating_add(call.arguments.len())
            }),
        ProviderMessage::Tool {
            tool_call_id,
            content,
            is_error,
        } => framing
            .saturating_add(tool_call_id.len())
            .saturating_add(content.len())
            .saturating_add(if *is_error { 1 } else { 0 }),
    }
}

/// 按 [`estimated_message_bytes`] 估算整组消息的字节数（饱和求和）。
pub fn estimated_context_bytes(messages: &[ProviderMessage]) -> usize {
    messages.iter().fold(0usize, |total, message| {
        total.saturating_add(estimated_message_bytes(message))
    })
}

/// 把字节估算换算成估算 token 数（向上取整，固定每 token 字节数，不是分词器）。
pub fn estimated_tokens_for_bytes(bytes: usize) -> usize {
    bytes.div_ceil(config::CONTEXT_BYTES_PER_ESTIMATED_TOKEN)
}

/// 对一次即将发出的模型请求应用上下文策略。
///
/// 返回的 `messages` 是输入 `messages` 的压缩副本；输入本身不被修改。没有设置任何限额时
/// 原样返回消息，只填充统计。
pub fn apply_context_policy(messages: &[ProviderMessage], policy: &ContextPolicy) -> ContextPlan {
    let budget = policy.effective_budget_bytes();
    let bytes_before = estimated_context_bytes(messages);
    let messages_before = messages.len();
    let empty_stats = |messages_after: usize, bytes_after: usize| ContextStats {
        requests: 1,
        messages_before,
        messages_after,
        bytes_before,
        bytes_after,
        budget_bytes: budget,
        ..ContextStats::default()
    };

    if !policy.has_limits() {
        return ContextPlan {
            messages: messages.to_vec(),
            stats: empty_stats(messages_before, bytes_before),
        };
    }

    let mut working = messages.to_vec();
    let mut truncated_working: BTreeSet<usize> = BTreeSet::new();
    if let Some(limit) = policy.max_tool_result_bytes {
        for (index, message) in working.iter_mut().enumerate() {
            let ProviderMessage::Tool { content, .. } = message else {
                continue;
            };
            if content.len() > limit {
                *content = truncate_tool_content(content, limit);
                truncated_working.insert(index);
            }
        }
    }

    // 轮次：每条用户消息开启新一轮；它们之前的非系统消息属于“前导组”；系统消息不属于任何组。
    let mut groups: Vec<RoundGroup> = Vec::new();
    let mut group_of: Vec<Option<usize>> = vec![None; working.len()];
    let mut current_group: Option<usize> = None;
    for (index, message) in working.iter().enumerate() {
        if matches!(message, ProviderMessage::System(_)) {
            continue;
        }
        if matches!(message, ProviderMessage::User(_)) {
            let group = groups.len();
            groups.push(RoundGroup {
                is_round: true,
                members: vec![index],
            });
            group_of[index] = Some(group);
            current_group = Some(group);
            continue;
        }
        let group = match current_group {
            Some(group) => group,
            None => {
                let group = groups.len();
                groups.push(RoundGroup {
                    is_round: false,
                    members: Vec::new(),
                });
                current_group = Some(group);
                group
            }
        };
        groups[group].members.push(index);
        group_of[index] = Some(group);
    }

    // 保护组：最近 max(1, keep_recent_turns) 轮（含当前轮）；没有用户消息时保护最后一组。
    let protected_count = policy.keep_recent_turns.unwrap_or(1).max(1);
    let round_ids: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| group.is_round)
        .map(|(id, _)| id)
        .collect();
    let mut protected: BTreeSet<usize> = BTreeSet::new();
    if round_ids.is_empty() {
        if let Some(last) = groups.len().checked_sub(1) {
            protected.insert(last);
        }
    } else {
        let start = round_ids.len().saturating_sub(protected_count);
        protected.extend(round_ids[start..].iter().copied());
    }

    // 工具配对块：带 tool_calls 的助手消息 + 它的全部工具结果。块内消息跨组时整块钉住，
    // 避免删除任一轮次时拆散调用与结果。
    let mut blocks: Vec<Vec<usize>> = Vec::new();
    let mut block_of: Vec<Option<usize>> = vec![None; working.len()];
    for index in 0..working.len() {
        let ProviderMessage::Assistant { tool_calls, .. } = &working[index] else {
            continue;
        };
        if tool_calls.is_empty() {
            continue;
        }
        let mut members = vec![index];
        for (later, message) in working.iter().enumerate().skip(index + 1) {
            let ProviderMessage::Tool { tool_call_id, .. } = message else {
                continue;
            };
            if block_of[later].is_none()
                && tool_calls
                    .iter()
                    .any(|call| call.id.as_str() == tool_call_id.as_str())
            {
                members.push(later);
            }
        }
        let block = blocks.len();
        for &member in &members {
            block_of[member] = Some(block);
        }
        blocks.push(members);
    }

    // 原子：系统消息（钉住）、工具配对块、其余单条消息。
    let mut atoms: Vec<MessageAtom> = Vec::new();
    let mut covered = vec![false; working.len()];
    for (index, message) in working.iter().enumerate() {
        if matches!(message, ProviderMessage::System(_)) {
            atoms.push(MessageAtom {
                members: vec![index],
                group: None,
                pinned: true,
            });
            covered[index] = true;
        }
    }
    for block in &blocks {
        let mut block_groups: BTreeSet<usize> = BTreeSet::new();
        for &member in block {
            if let Some(group) = group_of[member] {
                block_groups.insert(group);
            }
        }
        let single_group = block_groups.len() == 1;
        atoms.push(MessageAtom {
            members: block.clone(),
            group: if single_group {
                block_groups.iter().next().copied()
            } else {
                None
            },
            pinned: !single_group,
        });
        for &member in block {
            covered[member] = true;
        }
    }
    for index in 0..working.len() {
        if covered[index] {
            continue;
        }
        atoms.push(MessageAtom {
            members: vec![index],
            group: group_of[index],
            pinned: false,
        });
        covered[index] = true;
    }

    let mut dropped = vec![false; working.len()];
    // 轮数限额：直接删除保留窗口之前的所有可丢组（包括前导组）。
    if policy.keep_recent_turns.is_some() {
        for group in 0..groups.len() {
            if !protected.contains(&group) {
                drop_droppable_atoms(group, &atoms, &mut dropped);
            }
        }
    }
    // 总预算：从最旧的未保护组开始删除，直到预算满足或没有可丢组。
    // 摘要占位是可选的提示，不参与这里的删减决策（否则为放下一小段历史反而新增一条
    // 较大的占位会越删越多）；它只在剩余预算放得下时才插入。
    if let Some(budget) = budget {
        loop {
            let retained_bytes = retained_context_bytes(&working, &dropped);
            if retained_bytes <= budget {
                break;
            }
            let mut dropped_group = false;
            for group in 0..groups.len() {
                if protected.contains(&group) {
                    continue;
                }
                if drop_droppable_atoms(group, &atoms, &mut dropped) {
                    dropped_group = true;
                    break;
                }
            }
            if !dropped_group {
                break;
            }
        }
    }

    let selected: Vec<usize> = (0..working.len())
        .filter(|&index| !dropped[index])
        .collect();
    let dropped_messages = working.len() - selected.len();
    let dropped_groups = groups
        .iter()
        .filter(|group| group.members.iter().any(|&member| dropped[member]))
        .count();
    let first_dropped = (0..working.len()).find(|&index| dropped[index]);
    let placeholder_position =
        first_dropped.map(|first| selected.iter().filter(|&&index| index < first).count());
    let placeholder = if policy.summary_placeholder && dropped_messages > 0 {
        let text = summary_placeholder_text(dropped_messages, dropped_groups);
        let placeholder_fits = budget.map_or(true, |budget| {
            retained_context_bytes(&working, &dropped).saturating_add(estimated_message_bytes(
                &ProviderMessage::System(text.clone()),
            )) <= budget
        });
        placeholder_fits.then_some(text)
    } else {
        None
    };

    let mut final_messages: Vec<ProviderMessage> = Vec::with_capacity(selected.len() + 1);
    let mut truncated_final: BTreeSet<usize> = BTreeSet::new();
    let mut summaries_added = 0usize;
    for (position, &index) in selected.iter().enumerate() {
        if placeholder_position == Some(position) {
            if let Some(text) = &placeholder {
                final_messages.push(ProviderMessage::System(text.clone()));
                summaries_added += 1;
            }
        }
        let final_index = final_messages.len();
        if truncated_working.contains(&index) {
            truncated_final.insert(final_index);
        }
        final_messages.push(working[index].clone());
    }
    if let Some(text) = &placeholder {
        if placeholder_position.map_or(true, |position| position >= selected.len()) {
            final_messages.push(ProviderMessage::System(text.clone()));
            summaries_added += 1;
        }
    }

    // 保护内容仍超预算时，继续缩短保留的工具结果（从最新到最旧），直到预算满足或所有
    // 工具结果都只剩截断标记。
    if let Some(budget) = budget {
        loop {
            let total = estimated_context_bytes(&final_messages);
            if total <= budget {
                break;
            }
            let mut excess = total - budget;
            let mut changed = false;
            for index in (0..final_messages.len()).rev() {
                let ProviderMessage::Tool { content, .. } = &mut final_messages[index] else {
                    continue;
                };
                let floor = truncation_marker(content.len()).len();
                if content.len() <= floor {
                    continue;
                }
                let target = content.len().saturating_sub(excess);
                let new_content = if target < floor {
                    truncation_marker(content.len())
                } else {
                    truncate_tool_content(content, target)
                };
                let saved = content.len().saturating_sub(new_content.len());
                if saved == 0 {
                    continue;
                }
                *content = new_content;
                truncated_final.insert(index);
                excess = excess.saturating_sub(saved);
                changed = true;
                if excess == 0 {
                    break;
                }
            }
            if !changed {
                break;
            }
        }
    }

    let bytes_after = estimated_context_bytes(&final_messages);
    let over_budget = budget.is_some_and(|budget| bytes_after > budget);
    ContextPlan {
        stats: ContextStats {
            requests: 1,
            messages_before,
            messages_after: final_messages.len(),
            messages_dropped: dropped_messages,
            tool_results_truncated: truncated_final.len(),
            summaries_added,
            bytes_before,
            bytes_after,
            budget_bytes: budget,
            over_budget,
        },
        messages: final_messages,
    }
}

struct RoundGroup {
    is_round: bool,
    members: Vec<usize>,
}

struct MessageAtom {
    members: Vec<usize>,
    group: Option<usize>,
    pinned: bool,
}

fn drop_droppable_atoms(group: usize, atoms: &[MessageAtom], dropped: &mut [bool]) -> bool {
    let mut changed = false;
    for atom in atoms {
        if atom.group != Some(group) || atom.pinned {
            continue;
        }
        for &member in &atom.members {
            if !dropped[member] {
                dropped[member] = true;
                changed = true;
            }
        }
    }
    changed
}

fn retained_context_bytes(messages: &[ProviderMessage], dropped: &[bool]) -> usize {
    messages
        .iter()
        .enumerate()
        .filter(|(index, _)| !dropped[*index])
        .fold(0usize, |total, (_, message)| {
            total.saturating_add(estimated_message_bytes(message))
        })
}

fn truncation_marker(omitted_bytes: usize) -> String {
    format!(
        "{}{omitted_bytes}{}",
        config::CONTEXT_TRUNCATION_MARKER_START,
        config::CONTEXT_TRUNCATION_MARKER_END
    )
}

/// 把工具结果压缩到至多 `max_bytes` 字节：保留能放下的 UTF-8 前缀并附加省略字节数。
///
/// 当限额连完整标记都放不下时，返回按字节截断后的标记本身（不返回原文），因此只要限额
/// 足够显示标记的一部分，截断就是明确可见的。
fn truncate_tool_content(content: &str, max_bytes: usize) -> String {
    let reserve = truncation_marker(content.len()).len();
    if max_bytes <= reserve {
        let marker = truncation_marker(content.len());
        return truncate_utf8_to(&marker, max_bytes).to_owned();
    }
    let prefix = truncate_utf8_to(content, max_bytes - reserve);
    let omitted = content.len() - prefix.len();
    format!("{prefix}{}", truncation_marker(omitted))
}

fn summary_placeholder_text(dropped_messages: usize, dropped_rounds: usize) -> String {
    format!(
        "{}{dropped_messages}{}{dropped_rounds}{}",
        config::CONTEXT_SUMMARY_PLACEHOLDER_START,
        config::CONTEXT_SUMMARY_PLACEHOLDER_MIDDLE,
        config::CONTEXT_SUMMARY_PLACEHOLDER_END
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(content: &str) -> ProviderMessage {
        ProviderMessage::Tool {
            tool_call_id: "call-1".to_owned(),
            content: content.to_owned(),
            is_error: false,
        }
    }

    #[test]
    fn default_policy_is_a_verbatim_passthrough() {
        let messages = vec![
            ProviderMessage::System("sys".to_owned()),
            ProviderMessage::User("hello".to_owned()),
            tool("result"),
        ];
        let plan = apply_context_policy(&messages, &ContextPolicy::default());
        assert_eq!(plan.messages, messages);
        assert_eq!(plan.stats.requests, 1);
        assert_eq!(plan.stats.messages_before, 3);
        assert_eq!(plan.stats.messages_after, 3);
        assert_eq!(plan.stats.bytes_before, plan.stats.bytes_after);
        assert_eq!(plan.stats.messages_dropped, 0);
        assert!(!plan.stats.over_budget);
    }

    #[test]
    fn token_budget_is_converted_to_bytes_deterministically() {
        let policy = ContextPolicy::default().with_max_estimated_tokens(10);
        assert_eq!(policy.effective_budget_bytes(), Some(40));
        assert_eq!(estimated_tokens_for_bytes(0), 0);
        assert_eq!(estimated_tokens_for_bytes(1), 1);
        assert_eq!(estimated_tokens_for_bytes(4), 1);
        assert_eq!(estimated_tokens_for_bytes(5), 2);
        let combined = policy.clone().with_max_total_bytes(1000);
        assert_eq!(combined.effective_budget_bytes(), Some(40));
    }

    #[test]
    fn policy_is_json_configurable_and_missing_fields_keep_defaults() {
        let empty: ContextPolicy =
            serde_json::from_str("{}").expect("empty policy JSON must use defaults");
        assert_eq!(empty, ContextPolicy::default());

        let configured: ContextPolicy = serde_json::from_str(
            r#"{"max_total_bytes":4096,"max_estimated_tokens":1024,"max_tool_result_bytes":512,"keep_recent_turns":2,"summary_placeholder":false,"overflow_behavior":"send"}"#,
        )
        .expect("policy JSON must deserialize");
        assert_eq!(configured.max_total_bytes, Some(4096));
        assert_eq!(configured.max_estimated_tokens, Some(1024));
        assert_eq!(configured.max_tool_result_bytes, Some(512));
        assert_eq!(configured.keep_recent_turns, Some(2));
        assert!(!configured.summary_placeholder);
        assert_eq!(configured.overflow_behavior, ContextOverflowBehavior::Send);
    }

    #[test]
    fn truncation_is_bounded_and_keeps_valid_utf8() {
        let content = "猫".repeat(1000);
        let truncated = truncate_tool_content(&content, 200);
        assert!(truncated.len() <= 200);
        assert!(truncated.starts_with('猫'));
        assert!(truncated.contains("context truncated"));
        assert!(truncated.contains("bytes omitted"));
        assert_ne!(truncated, content);

        // 限额远小于完整标记长度时仍不返回原文。
        let tiny = truncate_tool_content(&content, 8);
        assert!(tiny.len() <= 8);
        assert_ne!(tiny, content);
    }

    #[test]
    fn tool_pairs_are_kept_or_dropped_as_a_unit() {
        let call = crate::provider::ToolCall::new("call-old", "echo", "{}");
        let messages = vec![
            ProviderMessage::System("sys".to_owned()),
            ProviderMessage::User("old".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![call],
            },
            ProviderMessage::Tool {
                tool_call_id: "call-old".to_owned(),
                content: "x".repeat(5000),
                is_error: false,
            },
            ProviderMessage::User("now".to_owned()),
        ];
        let policy = ContextPolicy::default().with_max_tool_result_bytes(100);
        let plan = apply_context_policy(&messages, &policy);
        // 只设置每工具上限：旧轮次保留，但工具结果被截断并带标记。
        assert_eq!(plan.messages.len(), messages.len());
        assert_eq!(plan.stats.messages_dropped, 0);
        assert_eq!(plan.stats.tool_results_truncated, 1);
        let ProviderMessage::Tool { content, .. } = plan
            .messages
            .iter()
            .find(|message| matches!(message, ProviderMessage::Tool { .. }))
            .expect("旧轮次的工具结果仍应保留")
        else {
            panic!("应能找到工具结果");
        };
        assert!(content.len() <= 100);

        // 只设置轮数：旧轮次的助手调用与工具结果必须一起删除。
        let policy = ContextPolicy::default().with_keep_recent_turns(1);
        let plan = apply_context_policy(&messages, &policy);
        assert_eq!(plan.stats.messages_dropped, 3);
        assert!(matches!(&plan.messages[0], ProviderMessage::System(_)));
        assert!(matches!(
            plan.messages.last(),
            Some(ProviderMessage::User(_))
        ));
        assert!(
            !plan
                .messages
                .iter()
                .any(|message| matches!(message, ProviderMessage::Tool { .. }))
        );
    }
}
