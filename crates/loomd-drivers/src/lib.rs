pub mod acp;
mod auto;
mod selection;
pub use selection::{StartedSession, start_selected};
pub mod claude;
pub mod codex;
pub mod pi_rpc;
pub mod process;
pub mod registry;

pub use acp::AcpDriver;
pub use claude::ClaudeDriver;
pub use codex::CodexDriver;
pub use pi_rpc::PiRpcDriver;
pub use registry::{DefaultDriverFactory, check_providers_health};
