//! DuckDB instance, bounded blocking execution, cancellation and neutral result batches.
mod catalog;
mod codec;
mod control;
mod credentials;
mod ddl_refresh;
mod discovery;
mod error;
mod extensions;
mod file_claim;
mod functions;
mod guarded_crud;
mod guarded_ddl;
mod identity;
mod init;
mod instance;
mod memory;
mod metadata;
mod pg_typing;
mod projection;
mod relational;
mod runtime;
mod storage;
mod virtuals;
mod worker;

pub use init::DuckdbFactory;
pub use instance::DuckdbInstanceFactory;
