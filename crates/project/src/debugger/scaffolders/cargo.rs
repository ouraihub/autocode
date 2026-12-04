use std::path::{Path, PathBuf};

use async_trait::async_trait;
use dap::{DapScaffolder, ScaffoldContext, ScenarioCandidate, adapters::DebugAdapterName};
use gpui::SharedString;
use serde::Deserialize;
use task::TaskTemplate;

use super::{MAX_CANDIDATES_PER_SCAFFOLDER, preferred_adapter, worktree_relative_cwd};

/// Locator that turns the build tasks produced here into scenarios.
const CARGO_LOCATOR: SharedString = SharedString::new_static("rust-cargo-locator");
/// Adapters able to debug a Rust binary, most preferred first.
const RUST_ADAPTERS: &[&str] = &["CodeLLDB", "GDB"];
/// Cap on explicitly declared `[[bin]]` targets expanded per package.
const MAX_EXPLICIT_BINS: usize = 3;

pub(crate) struct CargoScaffolder;

#[derive(Deserialize)]
struct CargoManifest {
    package: Option<CargoPackage>,
    #[serde(default)]
    bin: Vec<CargoBin>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: Option<String>,
}

#[derive(Deserialize)]
struct CargoBin {
    name: Option<String>,
}

/// A cargo package discovered on disk.
struct CargoPackageDir {
    name: String,
    dir: PathBuf,
    explicit_bins: Vec<String>,
}

#[async_trait]
impl DapScaffolder for CargoScaffolder {
    fn name(&self) -> SharedString {
        SharedString::new_static("cargo-scaffolder")
    }

    async fn scaffold(&self, context: &ScaffoldContext) -> Vec<ScenarioCandidate> {
        let Some(adapter) = preferred_adapter(context, RUST_ADAPTERS) else {
            return Vec::new();
        };

        let mut candidates = Vec::new();
        for package in packages_to_probe(context).await {
            if candidates.len() >= MAX_CANDIDATES_PER_SCAFFOLDER {
                break;
            }
            candidates.extend(package_candidates(context, &package, &adapter).await);
        }
        candidates.truncate(MAX_CANDIDATES_PER_SCAFFOLDER);
        candidates
    }
}

/// Packages worth probing: the one owning the active buffer first, then the worktree root.
async fn packages_to_probe(context: &ScaffoldContext) -> Vec<CargoPackageDir> {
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
async fn nearest_package_dir(context: &ScaffoldContext) -> Option<CargoPackageDir> {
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

/// Reads `<dir>/Cargo.toml` and returns the package when the manifest declares one.
///
/// A missing manifest is the common case and stays silent; a malformed one is logged
/// because it means detection silently degrades for a project the user does have.
async fn read_package(context: &ScaffoldContext, dir: &Path) -> Option<CargoPackageDir> {
    let manifest_path = dir.join("Cargo.toml");
    if !context.fs.is_file(&manifest_path).await {
        return None;
    }
    let contents = match context.fs.load(&manifest_path).await {
        Ok(contents) => contents,
        Err(error) => {
            log::warn!("dap.scaffolder.manifest_unreadable kind=cargo error={error:#}");
            return None;
        }
    };
    let manifest: CargoManifest = match toml::from_str(&contents) {
        Ok(manifest) => manifest,
        Err(error) => {
            log::warn!("dap.scaffolder.manifest_invalid kind=cargo error={error}");
            return None;
        }
    };

    let name = manifest.package?.name?;
    let explicit_bins = manifest
        .bin
        .into_iter()
        .filter_map(|bin| bin.name)
        .filter(|bin| bin != &name)
        .take(MAX_EXPLICIT_BINS)
        .collect();

    Some(CargoPackageDir {
        name,
        dir: dir.to_path_buf(),
        explicit_bins,
    })
}

/// Builds the run and test candidates a single package supports.
async fn package_candidates(
    context: &ScaffoldContext,
    package: &CargoPackageDir,
    adapter: &DebugAdapterName,
) -> Vec<ScenarioCandidate> {
    let mut candidates = Vec::new();
    let cwd = worktree_relative_cwd(&context.worktree_root, &package.dir);

    if context.fs.is_file(&package.dir.join("src/main.rs")).await {
        candidates.push(run_candidate(
            format!("Debug {}", package.name),
            &package.name,
            None,
            &cwd,
            adapter,
        ));
    }

    for bin in &package.explicit_bins {
        candidates.push(run_candidate(
            format!("Debug {} ({bin})", package.name),
            &package.name,
            Some(bin),
            &cwd,
            adapter,
        ));
    }

    let has_lib = context.fs.is_file(&package.dir.join("src/lib.rs")).await;
    let has_tests = context.fs.is_dir(&package.dir.join("tests")).await;
    if has_lib || has_tests {
        candidates.push(ScenarioCandidate {
            label: format!("Debug {} tests", package.name),
            build: cargo_task(
                format!("Test {}", package.name),
                vec![
                    "test".to_owned(),
                    "-p".to_owned(),
                    package.name.clone(),
                    "--no-run".to_owned(),
                ],
                &cwd,
            ),
            adapter: adapter.clone(),
            locator: CARGO_LOCATOR,
        });
    }

    candidates
}

fn run_candidate(
    label: String,
    package: &str,
    bin: Option<&str>,
    cwd: &str,
    adapter: &DebugAdapterName,
) -> ScenarioCandidate {
    let mut args = vec!["build".to_owned(), "-p".to_owned(), package.to_owned()];
    if let Some(bin) = bin {
        args.push("--bin".to_owned());
        args.push(bin.to_owned());
    }
    ScenarioCandidate {
        label,
        build: cargo_task(format!("Build {package}"), args, cwd),
        adapter: adapter.clone(),
        locator: CARGO_LOCATOR,
    }
}

fn cargo_task(label: String, args: Vec<String>, cwd: &str) -> TaskTemplate {
    TaskTemplate {
        label,
        command: "cargo".to_owned(),
        args,
        cwd: Some(cwd.to_owned()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dap::{DapScaffolder, ScaffoldContext, adapters::DebugAdapterName};
    use fs::FakeFs;
    use gpui::{SharedString, TestAppContext};

    fn codelldb() -> DebugAdapterName {
        DebugAdapterName(SharedString::new_static("CodeLLDB"))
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
            available_adapters: vec![codelldb()],
        }
    }

    #[gpui::test]
    async fn test_scaffolds_binary_crate(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "Cargo.toml": "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\n",
                "src": {
                    "main.rs": "fn main() {}"
                }
            }),
            Some("/project/src/main.rs"),
        )
        .await;

        let candidates = CargoScaffolder.scaffold(&context).await;
        assert!(!candidates.is_empty(), "should detect the binary crate");

        let run = candidates.iter().find(|c| c.label.contains("Debug myapp"));
        assert!(run.is_some(), "should propose a run candidate");
        assert_eq!(run.unwrap().build.command, "cargo");
        assert!(run.unwrap().build.args.contains(&"build".to_owned()));
        assert!(run.unwrap().build.args.contains(&"-p".to_owned()));
    }

    #[gpui::test]
    async fn test_scaffolds_library_with_tests(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "Cargo.toml": "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n",
                "src": {
                    "lib.rs": "pub fn add(a: i32, b: i32) -> i32 { a + b }"
                }
            }),
            Some("/project/src/lib.rs"),
        )
        .await;

        let candidates = CargoScaffolder.scaffold(&context).await;
        let test_candidate = candidates.iter().find(|c| c.label.contains("tests"));
        assert!(
            test_candidate.is_some(),
            "library crate should propose a test candidate"
        );
        assert!(
            test_candidate
                .unwrap()
                .build
                .args
                .contains(&"test".to_owned()),
        );
    }

    #[gpui::test]
    async fn test_no_candidates_without_adapter(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            serde_json::json!({
                "Cargo.toml": "[package]\nname = \"myapp\"\nversion = \"0.1.0\"\n",
                "src": { "main.rs": "" }
            }),
        )
        .await;

        let context = ScaffoldContext {
            fs: fs as _,
            worktree_root: "/project".into(),
            active_file: None,
            available_adapters: vec![],
        };
        let candidates = CargoScaffolder.scaffold(&context).await;
        assert!(
            candidates.is_empty(),
            "without a matching adapter, no candidates should be proposed"
        );
    }

    #[gpui::test]
    async fn test_no_candidates_for_non_rust_project(cx: &mut TestAppContext) {
        let context = context_with_tree(
            cx,
            serde_json::json!({
                "package.json": r#"{"name":"js-app","scripts":{"start":"node index.js"}}"#,
                "index.js": "console.log('hi')"
            }),
            None,
        )
        .await;

        let candidates = CargoScaffolder.scaffold(&context).await;
        assert!(
            candidates.is_empty(),
            "a JS project should not produce cargo candidates"
        );
    }
}
