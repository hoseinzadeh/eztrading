//! The model side of the agent: any AI provider, through the generic
//! connections of `ezt_inference` (see `docs/inference.md`). Nothing here
//! knows a particular provider; a connection's provider mapping says which
//! wire format it speaks.

pub use ezt_inference::chat::{ChatMessage, ChatModel, ChatOptions, ChatReply, ChatRequest, HttpChat, Stop, ToolCall, ToolOutput, ToolSpec};

/// What the agent loop needs from a model. Tests implement it with scripted replies.
pub use ezt_inference::chat::ChatModel as Llm;
