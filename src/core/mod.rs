mod access;
pub mod crypto;

pub use access::Access;

/// For errors that nothing but their message is needed of
pub type DomainResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
