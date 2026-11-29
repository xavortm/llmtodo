//! The parts of the task view the owner can hide (LLM-656). The eye
//! button at the right end of the title row opens a checklist of them, as
//! the column heading menu does for the list. The choice applies to every
//! task, and `config.toml` keeps it. The title always shows. A hidden
//! description shows again while the owner edits it.

use gpui_kit::Action;

/// Shows or hides a part of the task view. The eye menu sends it, and the
/// workspace saves the choice.
#[derive(Action, Clone, PartialEq)]
#[action(namespace = task, no_json)]
pub struct TogglePart(pub Part);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// The priority button on the meta line.
    Priority,
    /// The label tags and the Labels button.
    Labels,
    /// The cost, the active time and the estimates.
    Cost,
    /// Depends on, Blocks and the Dependencies button.
    Deps,
    /// The "Locked by" bar of a claimed task.
    Lock,
    /// The "Analyzed by" bar.
    Analyzing,
    /// The review panel.
    Review,
    /// The git panel.
    Git,
    /// The description, with its tabs. It hides only in the preview: the
    /// editor always shows.
    Description,
}

impl Part {
    /// Every part, in the order the task view shows them.
    pub const ALL: [Part; 9] = [
        Part::Priority,
        Part::Labels,
        Part::Cost,
        Part::Deps,
        Part::Lock,
        Part::Analyzing,
        Part::Review,
        Part::Git,
        Part::Description,
    ];

    /// The first panel. The eye menu draws a line above it, so the small
    /// items of the meta line form their own group.
    pub const FIRST_PANEL: Part = Part::Lock;

    /// The entry in the eye menu. It is the name the part shows in the
    /// task view, so the owner finds it.
    pub fn label(self) -> &'static str {
        match self {
            Part::Priority => "Priority",
            Part::Labels => "Labels",
            Part::Cost => "Cost and time",
            Part::Deps => "Dependencies",
            Part::Lock => "Locked by",
            Part::Analyzing => "Analyzed by",
            Part::Review => "Review",
            Part::Git => "Git",
            Part::Description => "Description",
        }
    }

    /// The name of this part in the UI settings.
    pub fn setting(self) -> &'static str {
        match self {
            Part::Priority => "priority",
            Part::Labels => "labels",
            Part::Cost => "cost",
            Part::Deps => "deps",
            Part::Lock => "lock",
            Part::Analyzing => "analyzing",
            Part::Review => "review",
            Part::Git => "git",
            Part::Description => "description",
        }
    }

    pub fn from_setting(name: &str) -> Option<Part> {
        Part::ALL.into_iter().find(|p| p.setting() == name)
    }

    /// Whether Simplify UI hides this part anyway (LLM-586). It keeps the
    /// title, the description and the review panel.
    pub fn simplified(self) -> bool {
        !matches!(self, Part::Review | Part::Description)
    }
}

/// The parts named in `names`, a settings list. Unknown names drop out.
pub fn from_settings(names: &[String]) -> Vec<Part> {
    names.iter().filter_map(|n| Part::from_setting(n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_reads_back_from_its_setting() {
        for part in Part::ALL {
            assert_eq!(Part::from_setting(part.setting()), Some(part));
        }
        assert_eq!(Part::from_setting("title"), None);
    }

    #[test]
    fn unknown_names_drop_out() {
        let names = vec!["git".to_string(), "gone".to_string(), "cost".to_string()];
        assert_eq!(from_settings(&names), [Part::Git, Part::Cost]);
    }
}
