pub mod config;
pub mod driver;
pub mod error;
pub mod events;
pub mod store;

pub use config::{ApprovalMode, Config, DefaultsConfig, DriverKind, ProviderConfig};
pub use driver::{DriverFactory, DriverSession, ModelInfo, ProviderDriver, SessionStartOptions};
pub use error::{CoreError, Result};
pub use events::{
    ApprovalDecision, ApprovalOption, ApprovalOptionKind, ApprovalRequest, DriverCapabilities,
    ProviderHealth, RateLimitInfo, RuntimeEvent, StopReason, ToolCallStatus, UsageStats,
};
pub use store::{SessionMessage, SessionRecord, SessionStore};
