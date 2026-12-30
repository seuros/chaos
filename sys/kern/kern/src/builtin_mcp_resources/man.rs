use regex_lite::Regex;
use std::sync::LazyLock;

pub const MANUAL_INDEX_URI: &str = "chaos://man";
pub const MANUAL_PAGE_URI_TEMPLATE: &str = "chaos://man/{page}";
pub const MARKDOWN_MIME_TYPE: &str = "text/markdown";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManualPageSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    source: &'static str,
}

const MANUAL_PAGES: &[ManualPageSpec] = include!(concat!(env!("OUT_DIR"), "/manual_pages.rs"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedManualResource {
    Index,
    Page(&'static ManualPageSpec),
}

pub fn page_uri(page_id: &str) -> String {
    format!("chaos://man/{page_id}")
}

pub fn resolve_resource_uri(uri: &str) -> Result<Option<ResolvedManualResource>, String> {
    if uri == MANUAL_INDEX_URI {
        return Ok(Some(ResolvedManualResource::Index));
    }

    let Some(page_reference) = uri.strip_prefix("chaos://man/") else {
        return Ok(None);
    };
    let page_id = page_reference
        .split_once('#')
        .map_or(page_reference, |(page_id, _)| page_id);
    if page_id.is_empty() {
        return Err("missing page id in manual resource URI".to_string());
    }

    let page = MANUAL_PAGES
        .iter()
        .find(|page| page.id == page_id)
        .ok_or_else(|| format!("manual page not found: {page_id}"))?;
    Ok(Some(ResolvedManualResource::Page(page)))
}

pub fn index_json() -> Result<String, String> {
    let uris: Vec<_> = MANUAL_PAGES.iter().map(|page| page_uri(page.id)).collect();
    serde_json::to_string(&uris)
        .map_err(|err| format!("failed to serialize manual index resource: {err}"))
}

pub fn render_page(page: &ManualPageSpec) -> String {
    let mut rendered = rewrite_manual_links(without_document_title(page.source).trim_end());
    rendered.push_str("\n\nchaos://man\n");
    rendered
}

/// The resource URI identifies the page.
/// Only omit a leading H1, not section headings or headings later in the body.
fn without_document_title(source: &str) -> &str {
    let (heading, body) = source.split_once('\n').unwrap_or((source, ""));
    let heading = heading.trim_end_matches('\r');
    if heading == "#" || heading.starts_with("# ") || heading.starts_with("#\t") {
        body.trim_start_matches(['\r', '\n'])
    } else {
        source
    }
}

fn rewrite_manual_links(source: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[[^\]\n]*\]\(\./([a-zA-Z0-9_-]+\.[1-9])\.md(#[^)\s]*)?\)")
            .expect("manual link pattern")
    });
    LINK.replace_all(source, "chaos://man/$1$2").into_owned()
}

#[cfg(test)]
mod tests;
