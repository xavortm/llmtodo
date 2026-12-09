//! The window around the features: the workspace, the title and status
//! bars, the sidebar, the palette and shared widgets.

pub mod app_icon;
pub mod app_menus;
pub mod backdrop;
pub mod checklist;
pub mod drag_handle;
pub mod icons;
pub mod issue_menu;
pub mod layout;
pub mod mascot;
pub mod motion;
pub mod palette;
pub mod scrollbar;
pub mod shader;
pub mod sidebar;
pub mod simplify;
pub mod split;
pub mod theme;
pub mod tooltip;
pub mod unzoomed;
pub mod view_events;
pub mod view_history;
pub mod widgets;
pub mod workspace;

#[cfg(test)]
mod agents_tests;
#[cfg(test)]
mod app_menus_tests;
#[cfg(test)]
mod backdrop_tests;
#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod nav_load_tests;
#[cfg(test)]
mod perf_tests;
#[cfg(test)]
mod redraw_tests;
#[cfg(test)]
mod scrollbar_tests;
#[cfg(test)]
mod shader_tests;
#[cfg(test)]
mod sidebar_tests;
#[cfg(test)]
mod slow_db_tests;
#[cfg(test)]
mod start_cache_tests;
#[cfg(test)]
pub mod tests;
#[cfg(test)]
mod title_bar_tests;
#[cfg(test)]
mod trackers_tests;
#[cfg(test)]
mod update_tests;
