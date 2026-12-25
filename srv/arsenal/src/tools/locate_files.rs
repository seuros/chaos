//! MCP tool: locate_files — local fuzzy file path search.

use std::num::NonZero;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use chaos_locate::FuzzyQuery;
use chaos_locate::TopMatches;
use ignore::WalkBuilder;
use mcp_host::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::ChaosCtx;
use crate::ChaosServer;
use crate::tools::deserialize_tool_params;
use crate::tools::tool_json_result;

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 2000;
const WALK_BUDGET: Duration = Duration::from_secs(30);

fn default_limit() -> usize {
    DEFAULT_LIMIT
}

fn default_include_hidden() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(deny_unknown_fields)]
pub struct LocateFilesParams {
    /// Fuzzy path query or glob pattern to search for.
    pattern: String,

    /// Directory to search in. Defaults to cwd.
    #[serde(default)]
    path: Option<String>,

    /// Maximum number of matching file paths to return.
    #[serde(default = "default_limit")]
    limit: usize,

    /// Whether hidden files and directories should be searched.
    #[serde(default = "default_include_hidden")]
    include_hidden: bool,
}

impl ChaosServer {
    /// Find files by fuzzy path query or glob pattern.
    #[mcp_tool(name = "locate_files", read_only = true, open_world = false)]
    async fn locate_files(
        &self,
        _ctx: ChaosCtx<'_>,
        params: Parameters<LocateFilesParams>,
    ) -> ToolResult {
        tool_json_result(execute_params_structured(params.0).await)
    }
}

pub async fn execute_structured(
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let params: LocateFilesParams = deserialize_tool_params(arguments)?;
    execute_params_structured(params).await
}

async fn execute_params_structured(params: LocateFilesParams) -> Result<serde_json::Value, String> {
    let pattern = params.pattern.trim();
    if pattern.is_empty() {
        return Err("pattern must not be empty".to_string());
    }

    let limit = params.limit.min(MAX_LIMIT);
    let limit = NonZero::new(limit).ok_or_else(|| "limit must be greater than zero".to_string())?;
    let search_path = PathBuf::from(params.path.as_deref().unwrap_or("."));
    verify_search_path(&search_path).await?;

    let pattern = pattern.to_string();
    let include_hidden = params.include_hidden;
    let results = tokio::task::spawn_blocking(move || {
        run_locate_search(&pattern, search_path, limit, include_hidden)
    })
    .await
    .map_err(|e| format!("search task failed: {e}"))??;

    let shown_match_count = results.matches.len();
    Ok(serde_json::json!({
        "matches": results.matches,
        "shown_match_count": shown_match_count,
        "total_match_count": results.total_match_count,
        "truncated": results.timed_out || results.total_match_count > shown_match_count,
        "timed_out": results.timed_out,
        "limit": limit.get(),
        "include_hidden": include_hidden,
    }))
}

async fn verify_search_path(path: &Path) -> Result<(), String> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|err| format!("unable to access `{}`: {err}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("path must be a directory: `{}`", path.display()));
    }
    Ok(())
}

fn path_has_hidden_component(path: &Path) -> bool {
    path.components().any(|component| {
        component.as_os_str().to_str().is_some_and(|component| {
            component.starts_with('.') && component != "." && component != ".."
        })
    })
}

pub fn run_locate_search(
    pattern: &str,
    search_path: PathBuf,
    limit: NonZero<usize>,
    include_hidden: bool,
) -> Result<LocateSearchOutput, String> {
    run_locate_search_within(pattern, search_path, limit, include_hidden, WALK_BUDGET)
}

fn run_locate_search_within(
    pattern: &str,
    search_path: PathBuf,
    limit: NonZero<usize>,
    include_hidden: bool,
    budget: Duration,
) -> Result<LocateSearchOutput, String> {
    let started = Instant::now();
    let mut timed_out = false;
    let visited = chaos_locate::VisitedDirs::default();
    let mut matches = TopMatches::new(limit);
    let fuzzy = (!pattern.contains(['*', '?'])).then(|| FuzzyQuery::new(pattern));
    let match_path = pattern.contains(['/', '\\']);
    let mut walk_builder = WalkBuilder::new(&search_path);
    walk_builder
        // Always include hidden paths in the underlying walk. The tool's
        // `include_hidden` contract is applied relative to `search_path`
        // below, so a hidden temp/workspace parent does not hide everything.
        .hidden(false)
        .follow_links(true)
        .same_file_system(true)
        .require_git(true)
        .filter_entry(move |entry| visited.first_visit(entry));

    for entry in walk_builder.build() {
        if started.elapsed() >= budget {
            timed_out = true;
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let full_path = entry.path();
        let relative_path = full_path.strip_prefix(&search_path).unwrap_or(full_path);
        if !include_hidden && path_has_hidden_component(relative_path) {
            continue;
        }
        let Some(relative_path_text) = relative_path.to_str() else {
            continue;
        };
        let score = if let Some(query) = &fuzzy {
            query.score(relative_path_text)
        } else {
            let match_text = if match_path {
                relative_path_text
            } else {
                relative_path
                    .file_name()
                    .and_then(|file_name| file_name.to_str())
                    .unwrap_or(relative_path_text)
            };
            wildcard_match(pattern, match_text).then_some(0)
        };
        if let Some(score) = score {
            matches.push(score, full_path.to_string_lossy().as_ref());
        }
    }

    Ok(LocateSearchOutput {
        total_match_count: matches.total(),
        matches: matches.into_sorted().map(|(_, path)| path).collect(),
        timed_out,
    })
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let mut pattern_index = 0usize;
    let mut text_index = 0usize;
    let mut star_pattern_index = None;
    let mut star_text_index = 0usize;

    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_pattern_index = Some(pattern_index);
            pattern_index += 1;
            star_text_index = text_index;
        } else if let Some(star_index) = star_pattern_index {
            pattern_index = star_index + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }

    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }

    pattern_index == pattern.len()
}

#[derive(Debug, PartialEq, Eq)]
pub struct LocateSearchOutput {
    pub matches: Vec<String>,
    pub total_match_count: usize,
    pub timed_out: bool,
}

/// Returns the auto-generated `ToolInfo` for schema extraction by core.
pub fn tool_info() -> mcp_host::prelude::ToolInfo {
    ChaosServer::locate_files_tool_info()
}

pub fn mount(
    router: mcp_host::registry::router::McpToolRouter<ChaosServer>,
) -> mcp_host::registry::router::McpToolRouter<ChaosServer> {
    router.with_tool(
        ChaosServer::locate_files_tool_info(),
        ChaosServer::locate_files_handler,
        None,
    )
}

#[cfg(test)]
#[path = "locate_files/tests.rs"]
mod tests;
