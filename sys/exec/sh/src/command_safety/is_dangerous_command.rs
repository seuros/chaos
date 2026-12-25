use crate::bash::Quoting;
use crate::bash::extract_bash_command;
use crate::bash::extract_shell_script_loose;
use crate::bash::loose_commands;
use std::path::Path;

pub fn command_might_be_dangerous(command: &[String]) -> bool {
    command_with_literals_might_be_dangerous(command, &[])
}

pub fn command_with_literals_might_be_dangerous(command: &[String], quoting: &[Quoting]) -> bool {
    let unquoted = Quoting::default();
    let words = command
        .iter()
        .enumerate()
        .map(|(i, word)| (word.as_str(), quoting.get(i).unwrap_or(&unquoted)));
    if is_dangerous_to_call_with_exec(words) {
        return true;
    }

    // Resolve the invocation first, then scan both plain and complex scripts once.
    extract_bash_command(command)
        .map(|(_, script)| script)
        .or_else(|| extract_shell_script_loose(command))
        .is_some_and(|script| {
            loose_commands(script).iter().any(|cmd| {
                is_dangerous_to_call_with_exec(cmd.iter().map(|(s, quoting)| (s.as_str(), quoting)))
            })
        })
}

fn is_git_global_option_with_value(arg: &str) -> bool {
    matches!(
        arg,
        "-C" | "-c"
            | "--config-env"
            | "--exec-path"
            | "--git-dir"
            | "--namespace"
            | "--super-prefix"
            | "--work-tree"
    )
}

fn is_git_global_option_with_inline_value(arg: &str) -> bool {
    matches!(
        arg,
        s if s.starts_with("--config-env=")
            || s.starts_with("--exec-path=")
            || s.starts_with("--git-dir=")
            || s.starts_with("--namespace=")
            || s.starts_with("--super-prefix=")
            || s.starts_with("--work-tree=")
    ) || ((arg.starts_with("-C") || arg.starts_with("-c")) && arg.len() > 2)
}

pub(crate) fn executable_name_lookup_key(raw: &str) -> Option<&str> {
    Path::new(raw).file_name()?.to_str()
}

/// Find the first matching git subcommand, skipping known global options that
/// may appear before it (e.g., `-C`, `-c`, `--git-dir`).
///
/// Shared with `is_safe_command` to avoid git-global-option bypasses.
pub(crate) fn find_git_subcommand<'a>(
    command: &'a [String],
    subcommands: &[&str],
) -> Option<(usize, &'a str)> {
    let cmd0 = command.first().map(String::as_str)?;
    if executable_name_lookup_key(cmd0) != Some("git") {
        return None;
    }

    let mut skip_next = false;
    for (idx, arg) in command.iter().enumerate().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }

        let arg = arg.as_str();

        if is_git_global_option_with_inline_value(arg) {
            continue;
        }

        if is_git_global_option_with_value(arg) {
            skip_next = true;
            continue;
        }

        if arg == "--" || arg.starts_with('-') {
            continue;
        }

        if subcommands.contains(&arg) {
            return Some((idx, arg));
        }

        // In git, the first non-option token is the subcommand. If it isn't
        // one of the subcommands we're looking for, we must stop scanning to
        // avoid misclassifying later positional args (e.g., branch names).
        return None;
    }

    None
}

fn is_dangerous_to_call_with_exec<'a>(
    mut words: impl Iterator<Item = (&'a str, &'a Quoting)>,
) -> bool {
    while let Some((name, _)) = words.next() {
        match executable_name_lookup_key(name) {
            Some("rm") => return rm_is_dangerous(words, std::env::var("HOME").ok().as_deref()),
            Some("sudo") => continue,
            _ => return false,
        }
    }
    false
}

/// `rm` is dangerous when forced, when it drops root protection, or when it
/// recurses into a target whose loss is unrecoverable. Options are recognised
/// in any spelling and position up to `--`, the way GNU and BSD `rm` read them.
fn rm_is_dangerous<'a>(
    args: impl Iterator<Item = (&'a str, &'a Quoting)>,
    home: Option<&str>,
) -> bool {
    let mut force = false;
    let mut recursive = false;
    let mut no_preserve_root = false;
    let mut targets = Vec::new();
    let mut options_done = false;

    for (arg, quoting) in args {
        if options_done || arg == "-" || !arg.starts_with('-') {
            targets.push((arg, quoting));
        } else if arg == "--" {
            options_done = true;
        } else if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = long.split_once('=').unwrap_or((long, ""));
            if name.is_empty() {
                continue;
            }
            if "force".starts_with(name) {
                force = true;
            } else if "interactive".starts_with(name) {
                force = never_prompts(value);
            }
            recursive |= "recursive".starts_with(name);
            no_preserve_root |= name.len() >= 3 && "no-preserve-root".starts_with(name);
        } else {
            for flag in arg[1..].chars() {
                match flag {
                    'f' => force = true,
                    'i' | 'I' => force = false,
                    'r' | 'R' => recursive = true,
                    _ => {}
                }
            }
        }
    }

    force
        || no_preserve_root
        || (recursive
            && targets
                .into_iter()
                .any(|(target, quoting)| is_critical_rm_target(target, quoting, home)))
}

/// Targets whose recursive removal is unrecoverable: the root, a top-level
/// directory, the home directory, the working directory or its parent, a
/// lone variable that might be empty, and bare globs, after `.` and `..` segments, repeated slashes and trailing
/// globs are folded away.
fn is_critical_rm_target(target: &str, quoting: &Quoting, home: Option<&str>) -> bool {
    let absolute = target.starts_with('/');
    let mut parts = Vec::new();
    let mut offset = 0;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|(_, last)| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            _ => parts.push((offset, part)),
        }
        offset += part.len() + 1;
    }
    while parts
        .last()
        .is_some_and(|&(start, part)| is_bare_glob(part, start, quoting))
    {
        parts.pop();
    }

    match parts.as_slice() {
        [] => !target.is_empty(),
        _ if parts.iter().all(|(_, part)| *part == "..") => true,
        [_] if absolute => true,
        [(start, only)] => {
            !quoting.protects(*start) && (only.starts_with('~') || is_unguarded_expansion(only))
        }
        _ => absolute && is_home_dir(&parts, home),
    }
}

/// A variable that may be empty or unset turns `$DIR/*` into `/*`; only the
/// `${DIR:?}` form, which aborts instead, is spared.
fn is_unguarded_expansion(part: &str) -> bool {
    part.starts_with('$') && !part.contains(":?")
}

fn never_prompts(value: &str) -> bool {
    !value.is_empty() && ["never", "no", "none"].iter().any(|v| v.starts_with(value))
}

fn is_bare_glob(part: &str, start: usize, quoting: &Quoting) -> bool {
    part.contains(['*', '?'])
        && part
            .char_indices()
            .all(|(i, ch)| ch == '.' || (matches!(ch, '*' | '?') && !quoting.protects(start + i)))
}

fn is_home_dir(parts: &[(usize, &str)], home: Option<&str>) -> bool {
    home.is_some_and(|home| {
        home.split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .eq(parts.iter().map(|(_, part)| *part))
    })
}

#[cfg(test)]
mod tests;
