//! SDK & Runtime Environment plugin module (ADR-0035).
//!
//! Central registry for language runtime configs, build configs, and LSP
//! detection strategies — all contributed by plugins.

pub mod registry;

pub use registry::{
    BuildConfig, BuildType, CandidateDetector, LanguageDetector, LspContribution, RuntimeConfig,
    SdkEntry, SdkRegistry, SdkSource,
};
