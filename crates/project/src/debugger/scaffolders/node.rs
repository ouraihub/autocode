use std::path::{Path, PathBuf};

use async_trait::async_trait;
use collections::HashMap;
use dap::{DapScaffolder, ScaffoldContext, ScenarioCandidate, adapters::DebugAdapterName};
use gpui::SharedString;
use serde::Deserialize;
use task::TaskTemplate;

use super::{MAX_CANDIDATES_PER_SCAFFOLDER, preferred_adapter, worktree_relative_cwd};

/// Locator that turns the build tasks produced here into scenarios.
const NODE_LOCATOR: SharedString = SharedString::new_static("Node");
/// The only adapter able to debug Node processes today.
const NODE_ADAPTERS: &[&str] = &["JavaScript"];
/// Scripts worth offering, in the order users most often debug them.
const INTERESTING_SCRIPTS: &[&str] = &["dev", "start", "serve", "test"];

pub(crate) struct NodeScaffolder;

#[derive(Deserialize)]
struct PackageJson {
    name: Option<String>,
    #[serde(default)]
    scripts: HashMap<String, String>,
}

/// A Node package discovered on disk.
struct NodePackageDir {
    name: String,
    dir: PathBuf,
    scripts: HashMap<String, String>,
}

#[async_trait]
impl DapScaffolder for NodeScaffolder {
    fn name(&self) -> SharedString {
        SharedString::new_static("node-scaffolder")
    }

    async fn scaffold(&self, context: &ScaffoldContext) -> Vec<ScenarioCandidate> {
        let Some(adapter) = preferred_adapter(context, NODE_ADAPTERS) else {
            return Vec::new();
        };

        let mut candidates = Vec::new();
        for package in packages_to_probe(context).await {
            if candidates.len() >= MAX_CANDIDATES_PER_SCAFFOLDER {
                break;
            }
            let package_manager = package_manager(context, &package.dir).await;
            candidates.extend(package_candidates(&package, package_manager, context, &adapter));
        }
        candidates.truncate(MAX_CANDIDATES_PER_SCAFFOLDER);
        candidates
    }
}

/// Packages worth probing: the one owning the active buffer first, then the worktree root.
async fn packages_to_probe(context: &ScaffoldContext) -> Vec<NodePackageDir> {
    let mut dirs = Vec::new();
    if let Some(active_package) = nearest_package_dir(context).await {
        dirs.push(active_package);
    }
    if !dirs.iter().any(|dir| dir.dir == context.worktree_root)
        && let Some(root) = read_package(context, &context.worktree_root).await
    {
        dirs.push(root);
    }
    dirs
}

/// Walks up from the active buffer to the worktree root looking for the owning package.
async fn nearest_package_dir(context: &ScaffoldContext) -> Option<NodePackageDir> {
    let mut dir = context.active_dir()?;
    loop {
        if let Some(package) = read_package(context, dir).await {
            return Some(package);
        }
        if dir == context.worktree_root {
            return None;
        }
        dir = dir.parent()?;
    }
}

/// Reads `<dir>/package.json` and returns the package when it declares usable scripts.
///
/// A missing manifest is the common case and stays silent; a malformed one is logged
/// because it means detection silently degrades for a project the user does have.
async fn read_package(context: &ScaffoldContext, dir: &Path) -> Option<NodePackageDir> {
    let manifest_path = dir.join("package.json");
    if !context.fs.is_file(&manifest_path).await {
        return None;
    }
    let contents = match context.fs.load(&manifest_path).await {
        Ok(contents) => contents,
        Err(error) => {
            log::warn!("dap.scaffolder.manifest_unreadable kind=node error={error:#}");
            return None;
        }
    };
    let manifest: PackageJson = match serde_json::from_str(&contents) {
        Ok(manifest) => manifest,
        Err(error) => {
            log::warn!("dap.scaffolder.manifest_invalid kind=node error={error}");
            return None;
        }
    };
    if manifest.scripts.is_empty() {
        return None;
    }

    let name = manifest.name.unwrap_or_else(|| {
        dir.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "node".to_owned())
    });

    Some(NodePackageDir {
        name,
        dir: dir.to_path_buf(),
        scripts: manifest.scripts,
    })
}

/// Detects the package manager from the lockfile committed next to the manifest.
async fn package_manager(context: &ScaffoldContext, dir: &Path) -> &'static str {
    for (lockfile, manager) in [
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
    ] {
        if context.fs.is_file(&dir.join(lockfile)).await {
            return manager;
        }
    }
    "npm"
}

/// Builds one candidate per interesting script the package declares.
fn package_candidates(
    package: &NodePackageDir,
    package_manager: &str,
    context: &ScaffoldContext,
    adapter: &DebugAdapterName,
) -> Vec<ScenarioCandidate> {
    let cwd = worktree_relative_cwd(&context.worktree_root, &package.dir);

    INTERESTING_SCRIPTS
        .iter()
        .filter(|script| package.scripts.contains_key(**script))
        .map(|script| ScenarioCandidate {
            label: format!("Debug {} {script}", package.name),
            build: TaskTemplate {
                label: format!("{package_manager} run {script}"),
                command: package_manager.to_owned(),
                args: vec!["run".to_owned(), (*script).to_owned()],
                cwd: Some(cwd.clone()),
                ..Default::default()
            },
            adapter: adapter.clone(),
            locator: NODE_LOCATOR,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dap::{DapScaffolder, ScaffoldContext, adapters::DebugAdapterName};
    use fs::FakeFs;
    use gpui::{SharedString, TestAppContext};

    fn js_adapter() -> DebugAdapterName {
        DebugAdapterName(SharedString::new_static("JavaScript"))
    }

    async fn context_with_tree(
        cx: &TestAppContext,
        json: serde_json::Value,
        active_file: Option<&str>,
    ) -> ScaffoldContext {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json).await;
        ScaffoldContext {
            fs: fs as _,
            worktree_root: "/project".into(),
            active_file: active_file.map(PathBuf::from),
            available_adapters: vec![js_adapter()],
        }
    }

    #[gpui::test]
    async fn test_scaffolds_node_project(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "package.json": r#"{"name":"myapp","scripts":{"start":"node index.js","test":"jest"}}"#,
                "package-lock.json": "{}",
                "index.js": ""
            }),
            Some("/project/index.js"),
        )
        .await;

        let candidates = NodeScaffolder.scaffold(&context).await;
        assert!(
            candidates.len() >= 2,
            "should detect start and test scripts, got {}: {:?}",
            candidates.len(),
            candidates.iter().map(|c| &c.label).collect::<Vec<_>>()
        );

        let start = candidates.iter().find(|c| c.label.contains("start"));
        assert!(start.is_some(), "should propose a start candidate");
        assert_eq!(start.unwrap().build.command, "npm");
        assert_eq!(
            start.unwrap().build.args,
            vec!["run".to_owned(), "start".to_owned()]
        );
    }

    #[gpui::test]
    async fn test_detects_pnpm(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "package.json": r#"{"name":"myapp","scripts":{"dev":"vite"}}"#,
                "pnpm-lock.yaml": ""
            }),
            None,
        )
        .await;

        let candidates = NodeScaffolder.scaffold(&context).await;
        assert!(!candidates.is_empty());
        assert_eq!(
            candidates[0].build.command, "pnpm",
            "should use pnpm when pnpm-lock.yaml is present"
        );
    }

    #[gpui::test]
    async fn test_no_candidates_without_adapter(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            serde_json::json!({
                "package.json": r#"{"name":"myapp","scripts":{"start":"node index.js"}}"#,
            }),
        )
        .await;

        let context = ScaffoldContext {
            fs: fs as _,
            worktree_root: "/project".into(),
            active_file: None,
            available_adapters: vec![],
        };
        let candidates = NodeScaffolder.scaffold(&context).await;
        assert!(candidates.is_empty());
    }

    #[gpui::test]
    async fn test_no_candidates_for_rust_project(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "Cargo.toml": "[package]\nname = \"myapp\"\n",
                "src": { "main.rs": "" }
            }),
            None,
        )
        .await;

        let candidates = NodeScaffolder.scaffold(&context).await;
        assert!(candidates.is_empty());
    }
}
