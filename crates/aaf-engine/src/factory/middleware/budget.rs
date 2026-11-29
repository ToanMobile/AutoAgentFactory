//! Stage 3 (`before_prompt`): mandatory whole-item priority prompt compaction.

use aaf_domain::middleware::{PromptSection, SectionId, compact_sections};

pub(super) fn compact(sections: &mut [PromptSection], max_bytes: usize) -> Vec<SectionId> {
    compact_sections(sections, max_bytes)
}
