mod connection;
mod error;
mod listener;
pub mod manager;
pub mod model;

pub use error::CoreError;
pub use manager::{spawn_manager, ManagerHandle};
pub use model::{ManagerCommand, ManagerEvent, RuleStatus};
