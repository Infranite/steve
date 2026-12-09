//! Knowledge base: sources, index, retrieval and citations
//!
//! Empty skeleton (slice I0); slices add their `mod` lines here.

steve_i18n::init!();

// K0: tokenizing, chunking, extraction, evaluation.
pub mod chunk;
pub mod eval;
pub mod extract_text;
pub mod seg;
#[cfg(test)]
mod testdata;

// K1: index and retrieval.
pub mod api;
pub mod index;
pub mod notes;
pub mod openviking;
pub mod port;
pub mod retrieve;
pub mod service;
pub mod sources;
pub mod state;
pub mod sync;

// K2: folder and file sources.
pub mod scan;
// K3: item and chat extraction, unified file-backed memory ingestion, synthesis, proposals.
pub mod candidates;
pub mod extract;
pub mod ingest;
pub mod memory_file;
pub mod policy;
pub mod profile;
pub mod proposals;
pub mod synthesis;

pub use api::routes;
pub use retrieve::{
    Hit, Purpose, Query, Retrieved, SEMANTIC_DOWN_NOTE, anchor_mems, record_use, retrieve,
    retrieve_all,
};
pub use sources::files::FilesLoader;
pub use sources::folder::{FolderLoader, FolderPolicy, scan_job};
pub use state::{KbEvent, Knowledge, emit_change};

// K4: prompts, citations, MCP tools, uses.
pub mod cite;
pub mod context;
pub mod tools;
pub mod uses;

pub use context::{KnowledgeContext, chat_context, session_context};

// K5: conversational configuration.
pub mod drafts;

// Provenance, subjects and the memory upkeep tools (knowledge page, knowledge steward).
pub mod party_memory;
pub mod provenance;
pub mod steward;
pub mod subjects;

fn read_api<T>(
    store: &steve_store::Store,
    f: impl FnOnce(&mut steve_store::R<'_>) -> steve_modules::ApiResult<T>,
) -> steve_modules::ApiResult<T> {
    store.read(|r| Ok::<_, steve_store::StoreError>(f(r)))?
}
