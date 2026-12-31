pub mod agent;
pub mod awake;
pub mod bench;
pub mod board;
pub mod channel;
pub mod compare;
pub mod coordinator;
pub mod id;
pub mod identity;
pub mod limits;
pub mod line;
pub mod process;
pub mod protocol;
pub mod report;
pub mod store;
pub mod submit;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
