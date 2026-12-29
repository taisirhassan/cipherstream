// Compiles the examples in the README along with the tests
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

// Core domain layer
pub mod core;

// Application layer
pub mod application;

// What nodes say to each other. The layers below build on this one.
pub mod protocol;

// Infrastructure layer
pub mod infrastructure;

// Sending and receiving files over the network
pub mod file_transfer;

// A running node, and how commands talk to it
pub mod control;
pub mod node;

// Re-export specific items to avoid ambiguous glob re-exports
pub use application::{ApplicationService, FileSystemService};
pub use core::crypto;
pub use core::domain::*;
pub use core::traits::*;
pub use infrastructure::{
    AppConfig, InMemoryEventPublisher, LibP2pNetworkService, RepositoryBuilder,
};
