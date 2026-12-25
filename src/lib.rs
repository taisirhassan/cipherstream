// Compiles the examples in the README along with the tests
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

// Core domain layer
pub mod core;

// Application layer
pub mod application;

// Infrastructure layer
pub mod infrastructure;

// File transfer protocol layer
pub mod file_transfer;

// A running node, and how commands talk to it
pub mod control;
pub mod node;

// Re-export specific items to avoid ambiguous glob re-exports
pub use application::{ApplicationService, FileSystemService, UseCases};
pub use core::crypto;
pub use core::domain::*;
pub use core::traits::*;
pub use file_transfer::{FileTransferCodec, FileTransferProtocol};
pub use infrastructure::{
    AppConfig, InMemoryEventPublisher, LibP2pNetworkService, RepositoryBuilder,
};
