use std::path::Path;

use tree_sitter::Node;
use tree_sitter::Parser;
use tree_sitter::Tree;
use tree_sitter_bash::LANGUAGE as BASH;

use crate::shell_detect::detect_shell_type;

/// Parse the provided bash source using tree-sitter-bash, returning a Tree on
/// success or None if parsing failed.
pub fn try_parse_shell(shell_lc_arg: &str) -> Option<Tree> {
    let lang = BASH.into();
    let mut parser = Parser::new();
    #[expect(clippy::expect_used)]
    parser.set_language(&lang).expect("load bash grammar");
    let old_tree: Option<&Tree> = None;
    parser.parse(shell_lc_arg, old_tree)
}

/// Parse a script which may contain multiple simple commands joined only by
/// the safe logical/pipe/sequencing operators: `&&`, `||`, `;`, `|`.
///
/// Returns `Some(Vec<command_words>)` if every command is a plain word‑only
/// command and the parse tree does not contain disallowed constructs
/// (parentheses, redirections, substitutions, control flow, etc.). Otherwise
/// returns `None`.
pub fn try_parse_word_only_commands_sequence(tree: &Tree, src: &str) -> Option<Vec<Vec<String>>> {
    plain_nodes(tree)?
        .into_iter()
        .map(|node| parse_plain_command_from_node(node, src, None))
        .collect()
}

/// Byte offsets of quoted or escaped shell metacharacters in the decoded word.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Quoting(Vec<usize>);

impl Quoting {
    pub(crate) fn protects(&self, offset: usize) -> bool {
        self.0.binary_search(&offset).is_ok()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlainSequence {
    pub commands: Vec<Vec<String>>,
    pub quoting: Vec<Vec<Quoting>>,
    /// First command that might run in a changed working directory.
    pub first_after_cd: Option<usize>,
}

/// Preorder traversal keeps commands in source order, including nested ones.
fn shell_nodes(tree: &Tree) -> impl Iterator<Item = Node<'_>> {
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let node = stack.pop()?;
        let start = stack.len();
        stack.extend(node.children(&mut cursor));
        stack[start..].reverse();
        Some(node)
    })
}

fn plain_nodes(tree: &Tree) -> Option<Vec<Node<'_>>> {
    if tree.root_node().has_error() {
        return None;
    }

    // List of allowed (named) node kinds for a "word only commands sequence".
    // If we encounter a named node that is not in this list we reject.
    const ALLOWED_KINDS: &[&str] = &[
        // top level containers
        "program",
        "list",
        "pipeline",
        // commands & words
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "number",
        "concatenation",
    ];
    // Allow only safe punctuation / operator tokens; anything else causes reject.
    const ALLOWED_PUNCT_TOKENS: &[&str] = &["&&", "||", ";", "|", "\"", "'"];

    let mut command_nodes = Vec::new();
    for node in shell_nodes(tree) {
        let kind = node.kind();
        if node.is_named() {
            if !ALLOWED_KINDS.contains(&kind) {
                return None;
            }
            if kind == "command" {
                command_nodes.push(node);
            }
        } else if !kind.trim().is_empty() && !ALLOWED_PUNCT_TOKENS.contains(&kind) {
            return None;
        }
    }

    Some(command_nodes)
}

fn parse_plain_sequence(tree: &Tree, src: &str) -> Option<PlainSequence> {
    let command_nodes = plain_nodes(tree)?;
    let mut commands = Vec::with_capacity(command_nodes.len());
    let mut quoting = Vec::with_capacity(command_nodes.len());
    for &node in &command_nodes {
        let mut args = Vec::new();
        commands.push(parse_plain_command_from_node(node, src, Some(&mut args))?);
        quoting.push(args);
    }
    // Non-final pipeline stages run in subshells. Keep the final stage:
    // zsh and bash with lastpipe can run it in the current shell.
    let first_after_cd = commands
        .iter()
        .zip(&command_nodes)
        .position(|(cmd, node)| {
            cmd.first().is_some_and(|name| name == "cd")
                && !node.next_sibling().is_some_and(|op| op.kind() == "|")
        })
        .map(|i| {
            // A direct fallback runs only if the directory change failed.
            let fallback = command_nodes[i]
                .next_sibling()
                .filter(|op| op.kind() == "||")
                .and_then(|op| op.next_sibling())
                .filter(|rhs| matches!(rhs.kind(), "command" | "pipeline"));
            fallback.map_or(i + 1, |rhs| {
                command_nodes.partition_point(|node| node.start_byte() < rhs.end_byte())
            })
        });
    Some(PlainSequence {
        commands,
        quoting,
        first_after_cd,
    })
}

/// The literal words of every command in a script, in source order, wherever
/// it sits: inside pipelines, lists, subshells, `$(…)` and backticks, or behind
/// redirections. Words that are not literal (expansions, assignments,
/// redirects) are left out, so this describes what a script runs but cannot
/// prove a script safe; use [`try_parse_word_only_commands_sequence`] for that.
pub fn every_command_words(script: &str) -> Vec<Vec<String>> {
    collect_command_words(script, |child| match child.kind() {
        "command_name" => child
            .named_child(0)
            .filter(|name| name.kind() == "word")
            .and_then(|name| unescaped_word_text(name, script)),
        "word" | "number" | "string" | "raw_string" => unescaped_word_text(child, script),
        _ => None,
    })
}

/// Like [`every_command_words`], but keeps every argument it can approximate:
/// quoted program names, escaped words and expansions written as-is. Meant
/// for spotting danger, where dropping a word hides it.
#[cfg(test)]
fn every_command_words_loose(script: &str) -> Vec<Vec<String>> {
    loose_commands(script)
        .into_iter()
        .map(|words| words.into_iter().map(|(word, _)| word).collect())
        .collect()
}

pub(crate) fn loose_commands(script: &str) -> Vec<Vec<(String, Quoting)>> {
    collect_command_words(script, |child| {
        let node = if child.kind() == "command_name" {
            child.named_child(0).filter(|name| {
                matches!(
                    name.kind(),
                    "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation"
                )
            })?
        } else {
            child
        };
        let mut quoting = Quoting::default();
        let word = decode_word(node, script, WordMode::Loose, Some(&mut quoting))?;
        Some((word, quoting))
    })
}

fn collect_command_words<T>(script: &str, word_of: impl Fn(Node<'_>) -> Option<T>) -> Vec<Vec<T>> {
    let Some(tree) = try_parse_shell(script) else {
        return Vec::new();
    };
    shell_nodes(&tree)
        .filter(|node| node.kind() == "command")
        .filter_map(|node| {
            let mut words = Vec::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if let Some(word) = word_of(child) {
                    words.push(word);
                } else if child.kind() == "command_name" {
                    return None;
                }
            }
            (!words.is_empty()).then_some(words)
        })
        .collect()
}

/// Approximates the word the shell would produce: quotes dropped, escapes
/// resolved, expansions kept as written so `"$HOME"` still reads as `$HOME`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WordMode {
    Plain,
    Loose,
}

fn decode_word(
    node: Node<'_>,
    script: &str,
    mode: WordMode,
    mut quoting: Option<&mut Quoting>,
) -> Option<String> {
    let mut word = String::with_capacity(node.byte_range().len());
    let mut append = |part: Node<'_>| {
        let raw = part.utf8_text(script.as_bytes()).ok()?;
        let mut push = |ch, protected| {
            if protected
                && matches!(ch, '*' | '?' | '$' | '~')
                && let Some(q) = &mut quoting
            {
                q.0.push(word.len());
            }
            word.push(ch);
        };
        match part.kind() {
            "word" | "number" => append_unescaped(raw, false, push),
            "string" => {
                if mode == WordMode::Plain && !literal_string(part) {
                    return None;
                }
                append_unescaped(raw.strip_circumfix('"', '"')?, true, push);
            }
            "raw_string" => raw
                .strip_circumfix('\'', '\'')?
                .chars()
                .for_each(|ch| push(ch, true)),
            "ansi_c_string" if mode == WordMode::Loose => raw
                .strip_prefix("$'")?
                .strip_suffix('\'')?
                .chars()
                .for_each(|ch| push(ch, true)),
            "simple_expansion" | "expansion" if mode == WordMode::Loose => word.push_str(raw),
            _ => return None,
        }
        Some(())
    };
    if node.kind() == "concatenation" {
        let mut cursor = node.walk();
        for part in node.named_children(&mut cursor) {
            append(part)?;
        }
        if mode == WordMode::Plain && word.is_empty() {
            return None;
        }
    } else {
        append(node)?;
    }
    Some(word)
}

/// Finds the script of a shell invoked with `-c` in any option cluster
/// (`-c`, `-lc`, `-ec`, `-xec`): the first operand once option parsing ends,
/// so options on either side of `-c` and positional parameters after the
/// script are tolerated.
pub fn extract_shell_script_loose(command: &[String]) -> Option<&str> {
    let (shell, args) = command.split_first()?;
    detect_shell_type(Path::new(shell))?;
    let mut args = args.iter().map(String::as_str);
    let mut saw_c = false;
    while let Some(arg) = args.next() {
        if matches!(arg, "--rcfile" | "--init-file") {
            args.next();
            continue;
        }
        if arg == "--" {
            return if saw_c { args.next() } else { None };
        }
        if arg.starts_with("--") {
            continue;
        }
        let Some(cluster) = arg.strip_prefix('-').or_else(|| arg.strip_prefix('+')) else {
            return saw_c.then_some(arg);
        };
        saw_c |= arg.starts_with('-') && cluster.contains('c');
        if cluster.ends_with('o') || cluster.ends_with('O') {
            args.next();
        }
    }
    None
}

pub fn extract_bash_command(command: &[String]) -> Option<(&str, &str)> {
    let [shell, flag, script] = command else {
        return None;
    };
    if !matches!(flag.as_str(), "-lc" | "-c") || detect_shell_type(Path::new(shell)).is_none() {
        return None;
    }
    Some((shell, script))
}

/// Returns the sequence of plain commands within a `bash -lc "..."` or
/// `zsh -lc "..."` invocation when the script only contains word-only commands
/// joined by safe operators.
pub fn parse_shell_lc_plain_commands(command: &[String]) -> Option<Vec<Vec<String>>> {
    let (_, script) = extract_bash_command(command)?;
    try_parse_word_only_commands_sequence(&try_parse_shell(script)?, script)
}

pub fn parse_shell_lc_plain_sequence(command: &[String]) -> Option<PlainSequence> {
    let (_, script) = extract_bash_command(command)?;

    let tree = try_parse_shell(script)?;
    parse_plain_sequence(&tree, script)
}

/// Returns the parsed argv for a single shell command in a here-doc style
/// script (`<<`), as long as the script contains exactly one command node.
pub fn parse_shell_lc_single_command_prefix(command: &[String]) -> Option<Vec<String>> {
    let (_, script) = extract_bash_command(command)?;
    let tree = try_parse_shell(script)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut command_node = None;
    let mut has_heredoc = false;
    for node in shell_nodes(&tree) {
        match node.kind() {
            "heredoc_redirect" => has_heredoc = true,
            "command" if command_node.is_some() => return None,
            "command" => command_node = Some(node),
            _ => {}
        }
    }
    if !has_heredoc {
        return None;
    }
    parse_heredoc_command_words(command_node?, script)
}

fn parse_plain_command_from_node(
    cmd: Node<'_>,
    src: &str,
    mut metadata: Option<&mut Vec<Quoting>>,
) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        let node = if child.kind() == "command_name" {
            child.named_child(0).filter(|name| name.kind() == "word")?
        } else {
            child
        };
        let quoting = metadata
            .as_mut()
            .map(|args| args.push_mut(Quoting::default()));
        words.push(decode_word(node, src, WordMode::Plain, quoting)?);
    }
    Some(words)
}

/// The word as the shell reads it outside quotes: a backslash makes the next
/// character literal and a backslash-newline disappears.
fn unescaped_word_text(node: Node<'_>, src: &str) -> Option<String> {
    decode_word(node, src, WordMode::Plain, None)
}

fn append_unescaped(text: &str, quoted: bool, mut push: impl FnMut(char, bool)) {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && (!quoted || matches!(chars.peek(), Some('\n' | '$' | '`' | '"' | '\\'))) {
            if let Some(escaped) = chars.next()
                && escaped != '\n'
            {
                push(escaped, true);
            }
        } else {
            push(ch, quoted && ch != '$');
        }
    }
}

fn parse_heredoc_command_words(cmd: Node<'_>, src: &str) -> Option<Vec<String>> {
    if cmd.kind() != "command" {
        return None;
    }

    let mut words = Vec::new();
    let mut cursor = cmd.walk();
    for child in cmd.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                if !matches!(word_node.kind(), "word" | "number")
                    || !is_literal_word_or_number(word_node)
                {
                    return None;
                }
                words.push(unescaped_word_text(word_node, src)?);
            }
            "word" | "number" => {
                if !is_literal_word_or_number(child) {
                    return None;
                }
                words.push(unescaped_word_text(child, src)?);
            }
            // Allow shell constructs that attach IO to a single command without
            // changing argv matching semantics for the executable prefix.
            "variable_assignment" | "comment" => {}
            kind if is_allowed_heredoc_attachment_kind(kind) => {}
            _ => return None,
        }
    }

    if words.is_empty() { None } else { Some(words) }
}

fn is_literal_word_or_number(node: Node<'_>) -> bool {
    if !matches!(node.kind(), "word" | "number") {
        return false;
    }
    let mut cursor = node.walk();
    node.named_children(&mut cursor).next().is_none()
}

fn is_allowed_heredoc_attachment_kind(kind: &str) -> bool {
    matches!(
        kind,
        "heredoc_body"
            | "simple_heredoc_body"
            | "heredoc_redirect"
            | "herestring_redirect"
            | "file_redirect"
            | "redirected_statement"
    )
}

fn literal_string(node: Node) -> bool {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .all(|part| part.kind() == "string_content")
}

#[cfg(test)]
mod tests;
