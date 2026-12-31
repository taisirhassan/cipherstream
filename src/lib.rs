// Compiles the examples in the README along with the tests
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExamples;

// Hashing, encryption, who can get what, and the error type that everything uses
pub mod core;

// What nodes say to each other. The layers below build on this one.
pub mod protocol;

// The network, and the files that a node keeps
pub mod infrastructure;

// Sending, receiving and sharing files over the network
pub mod file_transfer;

// A running node, and how commands talk to it
pub mod control;
pub mod node;

pub use core::{Access, DomainResult, crypto};
pub use infrastructure::{AppConfig, LibP2pNetworkService};
