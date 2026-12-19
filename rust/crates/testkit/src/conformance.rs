//! One conformance suite per repository trait.

#[macro_use]
mod case_support;
pub mod admission_receipts;
pub mod embedder;
pub mod host_operation_repository;
pub mod host_transport;
pub mod mcp_repository;
pub mod memory_repository;
pub mod native_admission;
pub mod native_backend;
pub mod output_store;
pub mod reranker;
pub mod retrieval_index;
pub mod sandbox_backend;
pub mod session_repository;
pub mod task_repository;
pub mod tool_contributor;
pub mod workspace_repository;
