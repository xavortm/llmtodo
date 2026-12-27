//! The task view: preview, tabs, the Markdown editor and its vim keys.

pub mod fold_highlighter;
pub mod history;
pub mod images;
pub mod panel_motion;
pub mod panel_resize;
pub mod parts;
pub mod preview;
pub mod review;
pub mod sections;
pub mod tab_bar;
pub mod task_view;
pub mod vim_editor;

#[cfg(test)]
mod images_tests;

#[cfg(test)]
mod wrap_tests;

#[cfg(test)]
mod review_tests;

#[cfg(test)]
mod prepared_tests;

#[cfg(test)]
mod tab_bar_tests;

#[cfg(test)]
mod panel_motion_tests;

#[cfg(test)]
mod try_it_tests;

#[cfg(test)]
mod parts_tests;
