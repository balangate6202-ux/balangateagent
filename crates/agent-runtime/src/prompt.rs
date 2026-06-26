//! Versioned prompt fragments. Per the parent spec, the system prompt is assembled
//! from independent fragments (identity, tool protocol, safety, ...) rather than one
//! monolithic string, so a skill can append fragments for a turn without rewriting the
//! whole prompt. Core fragments (tool protocol, safety) are marked so skills cannot
//! override or remove them.

use std::collections::HashSet;

/// Assembly order is the declaration order of these variants (derived `Ord`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
pub enum FragmentCategory {
    Identity,
    TaskPlanning,
    ToolProtocol,
    SearchCitation,
    Safety,
    UserPreferences,
    Skill,
}

/// One reusable, versioned piece of the system prompt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct PromptFragment {
    pub id: String,
    pub category: FragmentCategory,
    /// Core fragments cannot be overridden or removed by a skill.
    pub core: bool,
    pub text: String,
}

impl PromptFragment {
    pub fn new(
        id: impl Into<String>,
        category: FragmentCategory,
        core: bool,
        text: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            core,
            text: text.into(),
        }
    }
}

/// Assembles a system prompt from an ordered set of fragments.
#[derive(Debug, Clone, Default)]
pub struct PromptAssembler {
    fragments: Vec<PromptFragment>,
}

impl PromptAssembler {
    /// The built-in code-agent fragments. Tool protocol and safety are core.
    pub fn defaults() -> Self {
        let mut assembler = Self::default();
        assembler.add(PromptFragment::new(
            "identity",
            FragmentCategory::Identity,
            false,
            "You are a coding agent working inside an authorized workspace. Do not answer \
from memory; inspect the project with tools first.",
        ));
        assembler.add(PromptFragment::new(
            "tool-protocol",
            FragmentCategory::ToolProtocol,
            true,
            "Use the provided tools to inspect and edit the project. Locate code with the \
listing or search tools, read the file, then edit it. Call one tool at a time with \
structured tool calls.",
        ));
        assembler.add(PromptFragment::new(
            "safety",
            FragmentCategory::Safety,
            true,
            "Never claim a command, edit, or search succeeded without its recorded result. \
When the task is complete, reply with a short plain-text confirmation and no tool call. \
If a tool call is denied, do not retry the same call; adjust your approach or explain why \
you cannot proceed.",
        ));
        assembler
    }

    pub fn add(&mut self, fragment: PromptFragment) -> &mut Self {
        self.fragments.push(fragment);
        self
    }

    /// Ids of the core fragments, which skills may not override.
    pub fn core_ids(&self) -> HashSet<String> {
        self.fragments
            .iter()
            .filter(|f| f.core)
            .map(|f| f.id.clone())
            .collect()
    }

    /// Render the prompt, ordering fragments by category (stable within a category).
    pub fn assemble(&self) -> String {
        let mut ordered: Vec<&PromptFragment> = self.fragments.iter().collect();
        ordered.sort_by_key(|f| f.category);
        ordered
            .iter()
            .map(|f| f.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_assemble_in_category_order() {
        let prompt = PromptAssembler::defaults().assemble();
        let identity = prompt.find("You are a coding agent").unwrap();
        let tools = prompt.find("Use the provided tools").unwrap();
        let safety = prompt.find("Never claim").unwrap();
        assert!(identity < tools && tools < safety);
    }

    #[test]
    fn core_ids_are_tool_protocol_and_safety() {
        let core = PromptAssembler::defaults().core_ids();
        assert!(core.contains("tool-protocol"));
        assert!(core.contains("safety"));
        assert!(!core.contains("identity"));
    }

    #[test]
    fn appended_skill_fragment_sorts_last_and_appears() {
        let mut assembler = PromptAssembler::defaults();
        assembler.add(PromptFragment::new(
            "skill-x",
            FragmentCategory::Skill,
            false,
            "SKILL GUIDANCE",
        ));
        let prompt = assembler.assemble();
        assert!(prompt.ends_with("SKILL GUIDANCE"));
    }
}
