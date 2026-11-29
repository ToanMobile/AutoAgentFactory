//! Tier-2 harness settings for structured repo memory, progressive skill
//! loading, and hard prompt/execution guardrails (`aaf 0.7.0`).

use serde::{Deserialize, Serialize};

/// Hard compiled bounds enforced regardless of repo config.
pub const MAX_MEMORY_INJECT_BYTES_CAP: usize = 4096;
pub const MAX_SKILL_INLINE_K_CAP: usize = 5;
pub const MAX_SKILL_INLINE_BYTES_CAP: usize = 6144;
pub const MIN_PROMPT_MAX_BYTES: usize = 8192;
pub const DEFAULT_PROMPT_MAX_BYTES: usize = 49_152;

/// `[memory]` in `.autofactory/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    /// Enable structured cross-task memory injection and verified post-CLEAR distillation.
    pub enabled: bool,
    /// Maximum UTF-8 bytes of structured memories injected per prompt (default 2048, cap 4096).
    pub inject_max_bytes: usize,
    /// Maximum structured memory rows injected per prompt (default 6).
    pub inject_top_n: usize,
    /// Minimum decayed effective confidence (0..=100) to inject a memory (default 40).
    pub min_confidence: u8,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inject_max_bytes: 2048,
            inject_top_n: 6,
            min_confidence: 40,
        }
    }
}

impl MemoryConfig {
    pub fn effective_inject_bytes(&self) -> usize {
        self.inject_max_bytes.min(MAX_MEMORY_INJECT_BYTES_CAP)
    }
}

/// `[skills]` in `.autofactory/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    /// Enable progressive 2-tier skill loading (catalog + top-K matched excerpts).
    pub progressive: bool,
    /// Maximum skills whose body excerpts are inlined (default 2, cap 5).
    pub inline_top_k: usize,
    /// Maximum combined UTF-8 bytes of inlined skill excerpts (default 3072, cap 6144).
    pub inline_max_bytes: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            progressive: true,
            inline_top_k: 2,
            inline_max_bytes: 3072,
        }
    }
}

impl SkillsConfig {
    pub fn effective_top_k(&self) -> usize {
        self.inline_top_k.min(MAX_SKILL_INLINE_K_CAP)
    }

    pub fn effective_inline_bytes(&self) -> usize {
        self.inline_max_bytes.min(MAX_SKILL_INLINE_BYTES_CAP)
    }
}

/// `[prompt]` in `.autofactory/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptConfig {
    /// Hard UTF-8 byte ceiling on assembled prompts (default 48 KiB, floor 8 KiB).
    pub max_bytes: usize,
    /// Block before spawning a new run if the last N notes are identical `NO_CHANGE` notes (`0` = off).
    pub max_identical_no_change: u32,
}

impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_PROMPT_MAX_BYTES,
            max_identical_no_change: 2,
        }
    }
}

impl PromptConfig {
    pub fn effective_max_bytes(&self) -> usize {
        self.max_bytes.max(MIN_PROMPT_MAX_BYTES)
    }
}
