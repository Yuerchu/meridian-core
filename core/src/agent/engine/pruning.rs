//! Tool result pruning — trim old, large tool outputs before sending.
//!
//! Inspired by grok-build's `PruningConfig`. When the conversation grows long,
//! old tool results that nobody is looking at any more dominate the token count.
//! Compaction rewrites the whole history; this is cheaper and earlier — it trims
//! the content in place and lets compaction run less often.
//!
//! Three rules, applied from gentlest to harshest:
//!
//! 1. **Protected zone**: the most recent `keep_last_n` assistant rounds and
//!    their tool results are never touched.
//! 2. **Soft trim**: a tool result older than the protected zone and longer than
//!    `soft_threshold` characters keeps its first `head` and last `tail`
//!    characters, with a `[…trimmed…]` marker in between.
//! 3. **Hard clear**: a tool result older than `hard_age` assistant rounds is
//!    replaced entirely with a short marker.

use crate::provider::ChatMessage;

use super::super::tokenizer::TokenBudget;

/// Prune only when the history is more than half the window.
///
/// grok-build's `should_prune` gates its pruning the same way, and the gate is
/// what makes this a pressure response rather than a per-round ritual: below
/// half the window the history is cheap to send whole, and rewriting it would
/// change the cached prefix for nothing. Returns the tokens it freed.
pub(crate) fn maybe_prune(messages: &mut [ChatMessage], budget: &mut TokenBudget) -> usize {
    budget.update_estimate(messages);
    if !budget.needs_prune() {
        return 0;
    }
    let before = budget.current_estimate;
    prune_tool_results(messages, &PruningConfig::default());
    budget.update_estimate(messages);
    before.saturating_sub(budget.current_estimate)
}

pub(crate) struct PruningConfig {
    pub keep_last_n: usize,
    pub soft_threshold: usize,
    pub soft_head: usize,
    pub soft_tail: usize,
    pub hard_age: usize,
}

impl Default for PruningConfig {
    fn default() -> Self {
        Self {
            keep_last_n: 3,
            soft_threshold: 4000,
            soft_head: 1500,
            soft_tail: 1500,
            hard_age: 10,
        }
    }
}

const SOFT_MARKER: &str = "\n[…trimmed — tool output abbreviated…]\n";
const HARD_MARKER: &str = "[Tool result omitted — too old]";

/// Count assistant rounds from the end and prune old tool results in place.
///
/// A "round" is one assistant message (which may have tool calls after it).
/// Tool results belong to the round of the assistant message that issued them.
pub(crate) fn prune_tool_results(messages: &mut [ChatMessage], config: &PruningConfig) {
    // Count total assistant rounds, then assign each message an age
    // measured from the most recent round (age 0 = newest).
    let total_rounds = messages.iter().filter(|m| m.role == "assistant").count();
    if total_rounds == 0 {
        return;
    }

    // Forward pass: assign each message the 0-based round index of its
    // most recent preceding assistant. A tool result belongs to the
    // assistant that issued it (the one directly before it).
    let mut ages: Vec<usize> = vec![0; messages.len()];
    let mut current_round = 0;
    let mut in_round = false;
    for i in 0..messages.len() {
        if messages[i].role == "assistant" {
            if in_round {
                current_round += 1;
            }
            in_round = true;
        }
        // Convert forward index to age: age = (total_rounds - 1) - current_round
        ages[i] = if in_round {
            (total_rounds - 1).saturating_sub(current_round)
        } else {
            total_rounds // older than any round
        };
    }

    // Anthropic binds every `thinking` / `redacted_thinking` block to the exact
    // byte prefix preceding it; mutating any earlier tool result triggers an
    // unrecoverable 400 ("The block is bound to a different conversation").
    // Leave every message before the latest prefix-bound thinking row intact
    // and let compaction rewrite the history cleanly instead.
    let prefix_bound_floor = messages.iter().rposition(|m| {
        m.provider_state
            .as_ref()
            .is_some_and(|state| state.has_prefix_bound_thinking())
    });

    for (i, msg) in messages.iter_mut().enumerate() {
        if msg.role != "tool" {
            continue;
        }
        if prefix_bound_floor.is_some_and(|floor| i < floor) {
            continue;
        }

        let age = ages[i];

        if age < config.keep_last_n {
            continue;
        }

        // Pictures are the most expensive thing an old tool result carries,
        // and an envelope cannot be cut by characters: it becomes its text and
        // a count before either rule below sees it.
        if msg.origin == crate::provider::MessageOrigin::ToolParts {
            msg.content = crate::agent::tool_media::message_text(msg);
            msg.origin = crate::provider::MessageOrigin::Tool;
        }

        if age >= config.hard_age {
            msg.content = HARD_MARKER.to_string();
            continue;
        }

        if msg.content.len() >= config.soft_threshold {
            let chars: Vec<char> = msg.content.chars().collect();
            if chars.len() >= config.soft_threshold {
                let head: String = chars[..config.soft_head.min(chars.len())].iter().collect();
                let tail_start = chars.len().saturating_sub(config.soft_tail);
                let tail: String = chars[tail_start..].iter().collect();
                msg.content = format!("{head}{SOFT_MARKER}{tail}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An old picture is the most expensive thing to keep resending, and an
    /// envelope cut by characters would be a request the provider refuses.
    #[test]
    fn an_old_tool_picture_becomes_its_text() {
        let parts =
            r#"[{"type":"text","text":"shot"},{"type":"image_url","image_url":{"url":"data:image/png;base64,QUJD"}}]"#;
        let mut msgs = vec![
            user("hi"),
            assistant("round 0"),
            ChatMessage::tool_result_parts("c1", parts),
            assistant("round 1"),
        ];
        let config = PruningConfig {
            keep_last_n: 1,
            ..Default::default()
        };
        prune_tool_results(&mut msgs, &config);
        assert_eq!(msgs[2].origin, crate::provider::MessageOrigin::Tool);
        assert_eq!(msgs[2].content, "shot [+1 media]");
    }

    /// Five rounds, so the first tool result is old enough for the soft trim
    /// and young enough that only the window gate can keep it intact.
    fn history_with_an_old_big_result() -> Vec<ChatMessage> {
        let big = big_content(5_000);
        let mut msgs = vec![user("hi")];
        for i in 0..5 {
            msgs.push(assistant(&format!("round {i}")));
            msgs.push(tool(&format!("c{i}"), if i == 0 { &big } else { "small" }));
            msgs.push(user("ok"));
        }
        msgs
    }

    /// A history below half the window is sent as it was stored. Rewriting it
    /// here is what used to break the cached prefix on every round.
    #[test]
    fn below_half_the_window_rewrites_nothing() {
        let mut msgs = history_with_an_old_big_result();
        let before = msgs.iter().map(|m| m.content.clone()).collect::<Vec<_>>();
        let mut budget = TokenBudget::new("openai", "gpt-4o", 128_000, 16_384, None);
        let freed = maybe_prune(&mut msgs, &mut budget);
        assert_eq!(freed, 0);
        assert_eq!(before, msgs.iter().map(|m| m.content.clone()).collect::<Vec<_>>());
    }

    /// Above half the window the same history is trimmed, which is the whole
    /// reason the gate exists.
    #[test]
    fn above_half_the_window_trims_old_output() {
        let mut msgs = history_with_an_old_big_result();
        let mut budget = TokenBudget::new("openai", "gpt-4o", 1_000, 100, None);
        let freed = maybe_prune(&mut msgs, &mut budget);
        assert!(freed > 0);
        assert!(msgs[2].content.contains("trimmed"));
    }

    fn assistant(text: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: text.into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            tool_error: false,
            provider_state: None,
            origin: Default::default(),
            sent_at: None,
        }
    }

    fn tool(id: &str, content: &str) -> ChatMessage {
        ChatMessage::tool_result(id, content)
    }

    fn user(text: &str) -> ChatMessage {
        ChatMessage::user(text)
    }

    fn big_content(n: usize) -> String {
        "x".repeat(n)
    }

    #[test]
    fn recent_tool_results_are_untouched() {
        let big = big_content(5000);
        let mut msgs = vec![
            user("hi"),
            assistant("let me check"),
            tool("c1", &big),
            assistant("here you go"),
        ];
        let config = PruningConfig {
            keep_last_n: 3,
            ..Default::default()
        };
        prune_tool_results(&mut msgs, &config);
        assert_eq!(msgs[2].content.len(), 5000);
    }

    #[test]
    fn old_big_result_is_soft_trimmed() {
        let big = big_content(5000);
        let mut msgs = vec![
            user("hi"),
            assistant("round 0"),
            tool("c1", &big),
            user("ok"),
            assistant("round 1"),
            user("ok"),
            assistant("round 2"),
            user("ok"),
            assistant("round 3 (most recent)"),
        ];
        let config = PruningConfig {
            keep_last_n: 3,
            soft_threshold: 4000,
            soft_head: 100,
            soft_tail: 100,
            hard_age: 10,
        };
        prune_tool_results(&mut msgs, &config);
        assert!(msgs[2].content.contains("trimmed"));
        assert!(msgs[2].content.len() < 5000);
    }

    #[test]
    fn old_small_result_not_trimmed() {
        let mut msgs = vec![
            user("hi"),
            assistant("round 0"),
            tool("c1", "short result"),
            user("ok"),
            assistant("round 1"),
            user("ok"),
            assistant("round 2"),
            user("ok"),
            assistant("round 3"),
        ];
        let config = PruningConfig::default();
        prune_tool_results(&mut msgs, &config);
        assert_eq!(msgs[2].content, "short result");
    }

    #[test]
    fn very_old_result_is_hard_cleared() {
        let mut msgs = vec![user("hi"), assistant("old"), tool("c1", "some result")];
        // Add 10 more rounds to push the first tool result past hard_age.
        for i in 0..10 {
            msgs.push(user("ok"));
            msgs.push(assistant(&format!("round {}", i + 1)));
        }
        let config = PruningConfig {
            keep_last_n: 3,
            hard_age: 10,
            ..Default::default()
        };
        prune_tool_results(&mut msgs, &config);
        assert_eq!(msgs[2].content, HARD_MARKER);
    }

    #[test]
    fn empty_messages_no_panic() {
        let mut msgs: Vec<ChatMessage> = vec![];
        prune_tool_results(&mut msgs, &PruningConfig::default());
    }

    #[test]
    fn non_tool_messages_untouched() {
        let big = big_content(5000);
        let mut msgs = vec![
            user(&big),
            assistant("old round"),
            user("ok"),
            assistant("round 1"),
            user("ok"),
            assistant("round 2"),
            user("ok"),
            assistant("round 3"),
        ];
        let config = PruningConfig::default();
        prune_tool_results(&mut msgs, &config);
        assert_eq!(msgs[0].content.len(), 5000);
    }

    #[test]
    fn tool_results_before_anthropic_thinking_block_are_never_pruned() {
        use crate::provider::state::{
            AnthropicContentBlock, ProviderState, ProviderStatePayload, ProviderStateProducer,
        };

        let big = big_content(5000);
        let mut msgs = vec![user("hi"), assistant("old"), tool("c1", &big)];
        for i in 0..10 {
            msgs.push(user("ok"));
            let mut reply = assistant(&format!("round {}", i + 1));
            if i == 9 {
                reply.provider_state = Some(ProviderState {
                    version: 1,
                    producer: ProviderStateProducer {
                        vendor: "anthropic".into(),
                        protocol: "messages".into(),
                        model: "claude-opus-5".into(),
                    },
                    payload: ProviderStatePayload::AnthropicContentBlocks {
                        blocks: vec![AnthropicContentBlock {
                            position: 0,
                            block_json: r#"{"type":"thinking","thinking":"hm","signature":"sig"}"#.into(),
                        }],
                        provider_id: None,
                        prefix_digest: None,
                    },
                });
            }
            msgs.push(reply);
        }
        let config = PruningConfig {
            keep_last_n: 3,
            hard_age: 10,
            ..Default::default()
        };
        prune_tool_results(&mut msgs, &config);
        assert_eq!(
            msgs[2].content, big,
            "mutating a tool result before a prefix-bound Anthropic thinking block triggers 400"
        );
    }
}
