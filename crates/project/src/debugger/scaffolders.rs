pub(crate) mod cargo;
pub(crate) mod node;

use std::path::Path;

use dap::{ScaffoldContext, adapters::DebugAdapterName};
use task::VariableName;

/// Cap on candidates a single scaffolder may propose, keeping large monorepos usable.
pub(crate) const MAX_CANDIDATES_PER_SCAFFOLDER: usize = 8;

/// Picks the first adapter in `preferences` that is actually available.
///
/// Returns `None` when none is installed, so the scaffolder proposes nothing instead of
/// generating scenarios that cannot start.
pub(crate) fn preferred_adapter(
    context: &ScaffoldContext,
    preferences: &[&str],
) -> Option<DebugAdapterName> {
    preferences.iter().find_map(|preference| {
        context
            .available_adapters
            .iter()
            .find(|adapter| adapter.0.as_ref() == *preference)
            .cloned()
    })
}

/// Expresses `dir` relative to the worktree root as a `$ZED_WORKTREE_ROOT`-anchored path.
///
/// Scenarios can be written to `debug.json` and shared, so an absolute path would break
/// for every other checkout.
pub(crate) fn worktree_relative_cwd(worktree_root: &Path, dir: &Path) -> String {
    let root_variable = VariableName::WorktreeRoot.template_value();
    match dir.strip_prefix(worktree_root) {
        Ok(relative) if relative.as_os_str().is_empty() => root_variable,
        Ok(relative) => {
            let relative = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            format!("{root_variable}/{relative}")
        }
        Err(_) => root_variable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn worktree_relative_cwd_anchors_to_variable() {
        let root = PathBuf::from("/home/user/project");

        assert_eq!(
            worktree_relative_cwd(&root, &root),
            "$ZED_WORKTREE_ROOT",
            "package at the root must not gain a trailing separator"
        );
        assert_eq!(
            worktree_relative_cwd(&root, &root.join("crates").join("inner")),
            "$ZED_WORKTREE_ROOT/crates/inner",
            "nested package must stay relative so debug.json is portable"
        );
        assert_eq!(
            worktree_relative_cwd(&root, &PathBuf::from("/elsewhere/pkg")),
            "$ZED_WORKTREE_ROOT",
            "a path outside the worktree must fall back to the root, never leak absolute"
        );
    }
}
