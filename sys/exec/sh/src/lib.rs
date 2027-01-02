//! Command parsing and safety utilities shared across Chaos crates.

mod shell_detect;

pub mod bash;
pub mod command_safety;
pub mod parse_command;

pub use command_safety::is_dangerous_command;
pub use command_safety::is_safe_command;
pub use shell_detect::KnownShell;
pub use shell_detect::detect_shell_type;

#[cfg(test)]
pub(crate) fn vec_str(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}
