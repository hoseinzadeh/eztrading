//! The engine behind the `ezt-agent` command: an LLM agent held to the real SML
//! compiler. Also used by Strategy Studio (`core/studio`) for its AI features.
//! It works with any AI provider through the connections of `ezt_inference`.

pub mod agent;
pub mod chat;
pub mod compiler;
pub mod llm;
pub mod prompts;
pub mod settings;
