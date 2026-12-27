//! When a turn runs out of room, and what it does about it.
//!
//! Not a boolean. The two runners differ in three ways at once — whether a
//! preference can switch it off, whether a repeatedly failing summariser is
//! allowed to stop trying, and whether any of it is announced — and a flag per
//! difference would let combinations exist that neither runner has ever been.
//!
//! So it is a policy with two moments. `on_overflow` is recovery: the provider
//! has already refused the request, and something has to come out of the history
//! before it can be sent again. `between_rounds` is prevention: the budget says
//! the next request would be tight, and there is a quiet moment to fix it.
//!
//! Both policies now climb the same ladder in both moments — cheap pass, then a
//! summariser, then a blunt trim if that fails. What is left between them is
//! everything around the ladder rather than the ladder itself: the desktop's is
//! gated on a preference, guarded by a circuit breaker so a summariser that
//! keeps failing stops being asked, and narrated on `compact-start` /
//! `compact-done`. So the variants are really "attended" and "unattended", and
//! are named after their runners for historical reasons only.

use std::sync::Arc;

use crate::agent::{
    CompactCircuitBreaker, TokenBudget, mid_turn_compact, mid_turn_compact_remote, persist_mid_turn_summary,
    trim_to_context_limit,
};
use crate::db::sea::cap::Db;
use crate::events::{CompactDoneEvent, CompactOutcome, CompactStartEvent, CompactTrigger};
use crate::provider::{ChatMessage, ChatParams, ChatProvider, ToolDefinition};
use tokio_util::sync::CancellationToken;

use super::Emit;

/// Everything a compaction pass is allowed to touch.
pub(crate) struct Compacting<'a> {
    pub messages: &'a mut Vec<ChatMessage>,
    pub tools: &'a [ToolDefinition],
    pub budget: &'a mut TokenBudget,
    /// The turn's own provider. A summary written by a different model than the
    /// one being summarised for would be counted against the wrong tokenizer.
    pub provider: &'a dyn ChatProvider,
    pub params: &'a ChatParams,
    /// The tail compaction keeps, in tokens. See `TurnSetup::keep_recent`.
    pub keep_recent: usize,
    pub context_limit: usize,
    pub emit: Option<&'a dyn Emit>,
    pub conversation_id: &'a str,
    pub db: Option<&'a Db>,
    pub turn_id: Option<&'a str>,
    pub head_id: Option<&'a str>,
    pub provider_id: Option<&'a str>,
    pub provider_name: Option<&'a str>,
    pub cancel: Option<&'a CancellationToken>,
}

impl Compacting<'_> {
    /// The last resort, and the only step that cannot fail. Half the window and
    /// half the tail: deliberately harsher than the threshold path, because by
    /// the time anything calls this the alternative is a request that will be
    /// refused again.
    fn trim(&mut self) {
        trim_to_context_limit(
            self.messages,
            self.context_limit / 2,
            (self.keep_recent / 2).max(2_000),
            &self.budget.counter,
        );
        // Re-measured here rather than at each of the four call sites. Trimming
        // is the one step that always changes what the estimate describes, and
        // the caller sizes the retry's output allowance from it — a stale one
        // asks for room this just spent.
        self.budget.update_estimate(self.messages);
    }

    /// The one record that a pass happened at all. `announce` reaches a window
    /// that may not be open, and a successful summary logs nothing on its own,
    /// so without this the only evidence compaction ever ran is the token count
    /// not moving -- which is also what never running looks like. Counts only:
    /// nothing here comes from a message body.
    fn report(&self, trigger: &str, before: usize, rung: &str) {
        tracing::info!(
            conversation_id = %self.conversation_id,
            trigger,
            rung,
            before,
            after = self.budget.current_estimate,
            threshold = self.budget.compact_threshold,
            limit = self.context_limit,
            "compacted mid-turn"
        );
    }

    async fn try_remote_compact(&mut self) -> Result<usize, crate::agent::CompactError> {
        if !self.params.supports_remote_compaction {
            return Err(crate::agent::CompactError::NotSupported);
        }
        mid_turn_compact_remote(self.messages, self.budget, self.provider, self.params, self.keep_recent).await
    }

    async fn persist_summary(&self, summary: &str, usage: Option<crate::provider::TokenUsage>) {
        let Some(db) = self.db else { return };
        if let Err(error) = persist_mid_turn_summary(
            db,
            self.conversation_id,
            self.turn_id,
            self.head_id,
            self.keep_recent,
            &self.budget.counter,
            summary,
            usage,
            self.provider_id,
            self.provider_name,
            &self.params.model,
        )
        .await
        {
            tracing::warn!(
                conversation_id = %self.conversation_id,
                error = %error,
                "could not persist mid-turn compaction summary"
            );
        }
    }

    fn announce_start(&self, trigger: CompactTrigger) {
        let Some(emit) = self.emit else { return };
        let _ = emit.emit_compact_start(CompactStartEvent {
            conversation_id: self.conversation_id.to_string(),
            mid_turn: true,
            trigger,
        });
    }

    fn announce_done(
        &self,
        trigger: CompactTrigger,
        outcome: CompactOutcome,
        tokens_reclaimed: Option<usize>,
        error: Option<String>,
    ) {
        let Some(emit) = self.emit else { return };
        let _ = emit.emit_compact_done(CompactDoneEvent {
            conversation_id: self.conversation_id.to_string(),
            mid_turn: true,
            trigger,
            outcome,
            tokens_reclaimed: tokens_reclaimed.map(|tokens| tokens as u64),
            error,
        });
    }
}

pub enum CompactionPolicy {
    Attended {
        /// The assistant's `auto_compact_enabled`. Governs the threshold pass
        /// only — recovery from a refused request is not a preference, it is the
        /// alternative to giving up on the turn.
        enabled: bool,
        breaker: Arc<CompactCircuitBreaker>,
    },
    Unattended,
}

impl CompactionPolicy {
    /// The provider refused the request as too large.
    ///
    /// Leaves the estimate describing what is left, on every path: the caller
    /// sizes the retry's output allowance from it, and a stale one would ask for
    /// room the trim just spent.
    pub(crate) async fn on_overflow(&self, mut c: Compacting<'_>) {
        // Whatever the refused request was sized against.
        let before = c.budget.current_estimate;
        match self {
            CompactionPolicy::Unattended => {
                // The trim is the only recovery here: a summary would go to the
                // same provider that just refused this request.
                c.trim();
                c.report("api_error", before, "trim");
            }
            CompactionPolicy::Attended { breaker, .. } => {
                if !(c.budget.needs_compact() && breaker.can_compact()) {
                    c.trim();
                    c.report("api_error", before, "trim");
                    return;
                }
                c.announce_start(CompactTrigger::ApiError);
                if c.try_remote_compact().await.is_ok() {
                    breaker.record_success();
                    c.budget.update_estimate(c.messages);
                    c.announce_done(CompactTrigger::ApiError, CompactOutcome::RemoteCompacted, None, None);
                    c.report("api_error", before, "remote");
                    return;
                }
                let (rung, outcome, error) = match mid_turn_compact(
                    c.messages,
                    c.tools,
                    c.budget,
                    c.provider,
                    c.params,
                    c.keep_recent,
                    c.cancel,
                )
                .await
                {
                    Ok(done) => {
                        breaker.record_success();
                        c.budget.update_estimate(c.messages);
                        c.persist_summary(&done.summary, done.usage).await;
                        ("summary", CompactOutcome::Completed, None)
                    }
                    Err(error) => {
                        breaker.record_failure();
                        c.trim();
                        ("trim", CompactOutcome::Fallback, Some(error.to_string()))
                    }
                };
                c.announce_done(CompactTrigger::ApiError, outcome, None, error);
                c.report("api_error", before, rung);
            }
        }
    }

    /// The tool results are settled and the next request has not been built yet.
    pub(crate) async fn between_rounds(&self, mut c: Compacting<'_>) {
        c.budget.update_estimate(c.messages);
        if !c.budget.needs_compact() {
            return;
        }
        let before = c.budget.current_estimate;
        match self {
            CompactionPolicy::Unattended => {
                let mut rung = "summary";
                if c.try_remote_compact().await.is_ok() {
                    rung = "remote";
                } else {
                    match mid_turn_compact(
                        c.messages,
                        c.tools,
                        c.budget,
                        c.provider,
                        c.params,
                        c.keep_recent,
                        c.cancel,
                    )
                    .await
                    {
                        Ok(done) => {
                            c.persist_summary(&done.summary, done.usage).await;
                        }
                        Err(e) => {
                            tracing::warn!("Unattended mid-turn compact failed: {e}");
                            rung = "trim";
                            c.trim();
                        }
                    }
                }
                c.budget.update_estimate(c.messages);
                c.report("threshold", before, rung);
            }
            CompactionPolicy::Attended { enabled, breaker } => {
                if !(*enabled && breaker.can_compact()) {
                    return;
                }
                c.announce_start(CompactTrigger::Threshold);
                if let Ok(more) = c.try_remote_compact().await {
                    breaker.record_success();
                    c.budget.update_estimate(c.messages);
                    c.announce_done(
                        CompactTrigger::Threshold,
                        CompactOutcome::RemoteCompacted,
                        Some(more),
                        None,
                    );
                    c.report("threshold", before, "remote");
                    return;
                }
                match mid_turn_compact(
                    c.messages,
                    c.tools,
                    c.budget,
                    c.provider,
                    c.params,
                    c.keep_recent,
                    c.cancel,
                )
                .await
                {
                    Ok(done) => {
                        breaker.record_success();
                        c.budget.update_estimate(c.messages);
                        c.persist_summary(&done.summary, done.usage).await;
                        c.announce_done(
                            CompactTrigger::Threshold,
                            CompactOutcome::Completed,
                            Some(done.reclaimed),
                            None,
                        );
                        c.report("threshold", before, "summary");
                    }
                    Err(e) => {
                        tracing::warn!("Mid-turn compact failed: {e}");
                        breaker.record_failure();
                        c.trim();
                        c.budget.update_estimate(c.messages);
                        c.announce_done(
                            CompactTrigger::Threshold,
                            CompactOutcome::Fallback,
                            None,
                            Some(e.to_string()),
                        );
                        c.report("threshold", before, "trim");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{AgentResponse, ChatStream, ProviderError, ToolDefinition};

    /// Recovery that reaches for the model has already lost: the provider
    /// refused this very request a moment ago, and the summariser would go to
    /// the same one. Any call at all fails the test.
    struct NeverAsked;

    #[async_trait::async_trait]
    impl ChatProvider for NeverAsked {
        fn adapter_name(&self) -> &'static str {
            "NeverAsked"
        }

        async fn stream_chat_with_tools(
            &self,
            _messages: Vec<ChatMessage>,
            _tools: Vec<ToolDefinition>,
            _params: ChatParams,
        ) -> Result<ChatStream, ProviderError> {
            panic!("recovery asked the model to stream")
        }

        async fn chat(&self, _messages: Vec<ChatMessage>, _params: ChatParams) -> Result<String, ProviderError> {
            panic!("recovery asked the model for a summary")
        }

        async fn chat_with_tools(
            &self,
            _messages: Vec<ChatMessage>,
            _tools: Vec<ToolDefinition>,
            _params: ChatParams,
        ) -> Result<AgentResponse, ProviderError> {
            panic!("recovery asked the model")
        }
    }

    const LIMIT: usize = 32_000;

    fn budget() -> TokenBudget {
        TokenBudget::new("openai", "gpt-4o", LIMIT, 8_000, None)
    }

    fn compacting<'a>(
        messages: &'a mut Vec<ChatMessage>,
        budget: &'a mut TokenBudget,
        provider: &'a dyn ChatProvider,
        params: &'a ChatParams,
    ) -> Compacting<'a> {
        Compacting {
            messages,
            tools: &[],
            budget,
            provider,
            params,
            keep_recent: 2,
            context_limit: LIMIT,
            emit: None,
            conversation_id: "c1",
            db: None,
            turn_id: None,
            head_id: None,
            provider_id: None,
            provider_name: None,
            cancel: None,
        }
    }

    fn system(text: &str) -> ChatMessage {
        ChatMessage {
            role: "system".into(),
            ..ChatMessage::user(text)
        }
    }

    /// A history whose weight is one old tool result, with a short tail behind
    /// it that the cheap pass is not allowed to touch. Over the trim's own
    /// threshold as it stands, and under it once the tool result is truncated —
    /// which is the whole distinction being tested.
    fn one_heavy_tool_result() -> Vec<ChatMessage> {
        vec![
            system("you are helpful"),
            ChatMessage::tool_result("c1", &"word ".repeat(14_000)),
            ChatMessage::user("and then?"),
            ChatMessage::assistant("this"),
            ChatMessage::user("go on"),
            ChatMessage::assistant("that"),
        ]
    }

    /// OneBot has no summariser on the recovery path: an overflow is answered
    /// by keeping the tail. The old cheap pass used to truncate the tool result
    /// and keep every message, but that rewrite is what broke the cached
    /// prefix, so the recovery now pays for it by dropping turns instead.
    #[tokio::test]
    async fn overflow_recovery_discards_instead_of_rewriting() {
        let (mut messages, mut budget) = (one_heavy_tool_result(), budget());
        let before = messages.len();
        budget.update_estimate(&messages);
        let was = budget.current_estimate;

        CompactionPolicy::Unattended
            .on_overflow(compacting(
                &mut messages,
                &mut budget,
                &NeverAsked,
                &ChatParams::default(),
            ))
            .await;

        assert!(messages.len() < before, "the trim must have dropped a turn");
        assert!(
            budget.current_estimate < was,
            "freed nothing: {was} -> {}",
            budget.current_estimate
        );
    }

    /// And it is still only the first rung. A history with nothing truncatable
    /// in it has to lose messages, which is what the trim is for.
    #[tokio::test]
    async fn overflow_recovery_still_discards_when_truncating_is_not_enough() {
        let mut messages = vec![system("you are helpful")];
        for _ in 0..8 {
            messages.push(ChatMessage::user(&"word ".repeat(2_000)));
        }
        let (before, mut budget) = (messages.len(), budget());
        budget.update_estimate(&messages);

        CompactionPolicy::Unattended
            .on_overflow(compacting(
                &mut messages,
                &mut budget,
                &NeverAsked,
                &ChatParams::default(),
            ))
            .await;

        assert!(
            messages.len() < before,
            "nothing came out of a history that had to shrink"
        );
    }

    /// The caller sizes the retry's output allowance from the estimate, so an
    /// estimate describing the history as it was before the pass asks for room
    /// the pass just spent.
    #[tokio::test]
    async fn the_estimate_describes_what_is_left() {
        for messages in [one_heavy_tool_result(), vec![system("s"), ChatMessage::user("hi")]] {
            let (mut messages, mut budget) = (messages, budget());
            budget.update_estimate(&messages);

            CompactionPolicy::Unattended
                .on_overflow(compacting(
                    &mut messages,
                    &mut budget,
                    &NeverAsked,
                    &ChatParams::default(),
                ))
                .await;

            assert_eq!(budget.current_estimate, budget.counter.count_messages(&messages));
        }
    }
}
