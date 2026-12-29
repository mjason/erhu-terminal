use super::*;
use serde_json::Value;
mod handoff;
mod history;
mod repository;
mod runs;
mod search;
mod tasks;
pub(super) use handoff::list_handoffs;
pub(super) use tasks::inspect;

pub(super) fn run(project: &Project, action: &str, data: &[u8]) -> Result<Vec<u8>> {
    let options: Value = serde_json::from_slice(data)?;
    ensure!(options.is_object(), "Invalid workbench arguments");
    let root = &project.root;
    let value = match action {
        "history" | "conversation" | "resume" => history::run(root, action, &options)?,
        "gitSummary" | "review" | "record" | "reverseHunk" | "repoAction" | "ci" | "binaryPair" => {
            ensure!(project.git, "A Git repository is required");
            repository::handle(root, action, &options)?
        }
        "worktrees" | "createWorktrees" | "runAction" | "runDiff" => {
            ensure!(project.git, "A Git repository is required");
            runs::handle(root, action, &options)?
        }
        "saveHandoff" => handoff::save(root, &options)?,
        "quick" | "grep" => search::find(root, action == "grep", &options)?,
        _ => bail!("Unsupported workbench operation"),
    };
    Ok(serde_json::to_vec(&value)?)
}

fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .with_context(|| format!("Invalid {key}"))
}
