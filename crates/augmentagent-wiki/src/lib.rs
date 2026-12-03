//! Wiki layer for AugmentAgent.
//!
//! Owns filesystem layout + deterministic path helpers for the LLM-maintained
//! markdown knowledge base. No LLM logic lives here — callers in
//! `augmentagent-channel-email` drive the Claude spawns; this crate only
//! knows *where* files go and how to name them.

pub mod ask_context;
pub mod crm;
pub mod crm_contacts;
pub mod crm_mcp;
pub mod duplicates;
pub mod freshness;
pub mod gaps;
pub mod graph;
#[cfg(test)]
mod graph_tests;
pub mod identity;
pub mod index;
pub mod layout;
pub mod locks;
pub mod migrate;
pub mod normalize;
pub mod reader;
#[cfg(test)]
mod reader_tests;
pub mod resolve;
pub mod roles;
pub mod search;
pub mod slug;
pub mod strength;
pub mod tags;
pub mod touch;

pub use crm::{merge_person_page, MergeResult, PersonPatch};
pub use duplicates::{find_duplicates, DuplicateGroup, Evidence};
pub use identity::{Identities, IdentityIndex, PersonPage};
pub use graph::{build_graph, WikiGraph};
pub use index::{rebuild_index, IndexStats};
pub use layout::WikiLayout;
pub use locks::{with_page_lock, LOCK_TIMEOUT};
pub use normalize::{normalize_identity, IdentityKey};
pub use reader::WikiReader;
pub use resolve::{get_or_create_person, PersonTarget};
pub use slug::slug_from_email;
pub use tags::{public_tags, redact_owner_only, PageTags};
pub use touch::{TouchEvent, TouchKind, TouchSink};
