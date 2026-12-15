//! Memory system traits and data types
//!
//! Core trait definitions for the memory subsystem. Concrete implementations
//! live in `echo_state`.
//!
//! | Trait | Purpose |
//! |-------|---------|
//! | [`Store`] | Long-term KV storage with namespace isolation |
//! | [`Embedder`] | Text-to-vector embedding interface |
//! | [`ConversationStore`] | Conversation persistence (transcript read-model) |
//!
//! Runtime checkpointing (resume across process restarts) is handled by
//! `RuntimeStateStore` in `echo_agent::state`, not by this module.

pub mod conversation;
pub mod embedder;
pub mod scope;
pub mod store;
pub mod types;

pub use scope::MemoryScope;

pub use conversation::{
    CanonicalBlockPublicationDigest, Conversation, ConversationFilter, ConversationMeta,
    ConversationProjectionAuthority, ConversationProjectionCapability,
    ConversationProjectionEpochReceipt, ConversationProjectionEpochStatus,
    ConversationProjectionLifecycle, ConversationStore, EnsureConversationProjectionRequest,
    ManagedConversationDelete, ManagedConversationDeleteReceipt, ManagedConversationDeleteStatus,
    ManagedConversationImport, ManagedConversationMetadataUpdate,
    ManagedConversationMetadataUpdateReceipt, ManagedConversationMetadataUpdateStatus,
    NewConversation, PersistenceCallCapability, PersistenceCallContext,
    StoreHistoryConfirmedAnswer, StoreHistoryContentChunk, StoreHistoryContentRef,
    StoreHistoryContentRequest, StoreHistoryExecutionCoordinates, StoreHistoryField,
    StoreHistoryMessageInfo, StoreHistoryMetadataKind, StoreHistoryMetadataLookup,
    StoreHistoryMetadataNode, StoreHistoryMetadataNodes, StoreHistoryMetadataNodesRequest,
    StoreHistoryMetadataPage, StoreHistoryMetadataPageRequest, StoreHistoryMetadataRoot,
    StoreHistoryMetadataSelector, StoreHistoryNativeManifest, StoreHistoryNativeSource,
    StoreHistoryNativeView, StoreHistoryPage, StoreHistoryPageRequest, StoreHistoryPartHeader,
    StoreHistoryPartPage, StoreHistoryPartPageRequest, StoreHistoryProviderResponseCoordinates,
    StoreHistoryProviderSourceCoordinates, StoreHistorySnapshot, StoreHistoryToolCallHeader,
    StoreHistoryToolCallManifest, StoreHistoryToolCallPage, StoreHistoryToolCallPageRequest,
    StoredMessage, TranscriptProjectionApplyReceipt, TranscriptProjectionApplyStatus,
    TranscriptProjectionBatch, TranscriptProjectionConflictKind, TranscriptProjectionErrorClass,
    TranscriptProjectionItem, TranscriptProjectionSettlement, TranscriptProjectionSettlementStatus,
};
pub use embedder::Embedder;
pub use store::{SearchMode, SearchQuery, Store, StoreItem};
pub use types::{
    MemoryApproval, MemoryEvidence, MemoryEvidenceRole, MemoryMeta, MemoryProvenance, MemoryRisk,
    MemorySource, MemoryStatus, MemoryTrust, MemoryType, TypedMemoryValue,
};
