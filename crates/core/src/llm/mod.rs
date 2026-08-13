pub mod chat;
pub mod client;
pub mod ollama;
pub mod request_log;

pub use chat::{ChatAgentAction, ChatStepOptions, LlmTurnMessage};
pub use client::{
    append_log_chunk, apply_think_to_chat_body, context_overflow_compact_target,
    format_classify_digest_lines, format_policy_digest_line,
    format_policy_digest_line_from_classify, is_context_overflow_llm_error,
    is_empty_tools_turn_llm_error, next_prior_summary, parse_context_overflow_usage,
    should_compact_and_retry_llm_error, ClassifyResult, ClassifyVerdict, LlmClient,
};
