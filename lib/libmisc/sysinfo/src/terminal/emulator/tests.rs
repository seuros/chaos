use super::*;
use crate::terminal::tests::FakeEnvironment;
use pretty_assertions::assert_eq;

impl FakeEnvironment {
    fn with_tmux_client_info(mut self, termtype: Option<&str>, termname: Option<&str>) -> Self {
        self.tmux_client_info = TmuxClientInfo {
            termtype: termtype.map(ToString::to_string),
            termname: termname.map(ToString::to_string),
        };
        self
    }
}

impl TerminalEnvironment for FakeEnvironment {
    fn tmux_client_info(&self) -> TmuxClientInfo {
        self.tmux_client_info.clone()
    }
}

fn terminal_info(
    name: TerminalName,
    term_program: Option<&str>,
    version: Option<&str>,
    term: Option<&str>,
    multiplexer: Option<Multiplexer>,
) -> TerminalInfo {
    TerminalInfo {
        name,
        term_program: term_program.map(ToString::to_string),
        version: version.map(ToString::to_string),
        term: term.map(ToString::to_string),
        multiplexer,
    }
}

fn assert_detects(env: &FakeEnvironment, expected: TerminalInfo, user_agent: &str, case: &str) {
    let terminal = detect_terminal_info_from_env(env);
    assert_eq!(terminal, expected, "{case}_info");
    assert_eq!(terminal.user_agent_token(), user_agent, "{case}_user_agent");
}

#[test]
fn detects_term_program() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "iTerm.app")
            .with_var("TERM_PROGRAM_VERSION", "3.5.0")
            .with_var("WEZTERM_VERSION", "2024.2"),
        terminal_info(
            TerminalName::Iterm2,
            Some("iTerm.app"),
            Some("3.5.0"),
            None,
            None,
        ),
        "iTerm.app/3.5.0",
        "term_program_with_version",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "iTerm.app")
            .with_var("TERM_PROGRAM_VERSION", ""),
        terminal_info(TerminalName::Iterm2, Some("iTerm.app"), None, None, None),
        "iTerm.app",
        "term_program_without_version",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "iTerm.app")
            .with_var("WEZTERM_VERSION", "2024.2"),
        terminal_info(TerminalName::Iterm2, Some("iTerm.app"), None, None, None),
        "iTerm.app",
        "term_program_overrides_wezterm",
    );
}

#[test]
fn detects_iterm2() {
    assert_detects(
        &FakeEnvironment::new().with_var("ITERM_SESSION_ID", "w0t1p0"),
        terminal_info(TerminalName::Iterm2, None, None, None, None),
        "iTerm.app",
        "iterm_session_id",
    );
}

#[test]
fn detects_apple_terminal() {
    assert_detects(
        &FakeEnvironment::new().with_var("TERM_PROGRAM", "Apple_Terminal"),
        terminal_info(
            TerminalName::AppleTerminal,
            Some("Apple_Terminal"),
            None,
            None,
            None,
        ),
        "Apple_Terminal",
        "apple_term_program",
    );

    assert_detects(
        &FakeEnvironment::new().with_var("TERM_SESSION_ID", "A1B2C3"),
        terminal_info(TerminalName::AppleTerminal, None, None, None, None),
        "Apple_Terminal",
        "apple_term_session_id",
    );
}

#[test]
fn detects_ghostty() {
    assert_detects(
        &FakeEnvironment::new().with_var("TERM_PROGRAM", "Ghostty"),
        terminal_info(TerminalName::Ghostty, Some("Ghostty"), None, None, None),
        "Ghostty",
        "ghostty_term_program",
    );
}

#[test]
fn detects_vscode() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "vscode")
            .with_var("TERM_PROGRAM_VERSION", "1.86.0"),
        terminal_info(
            TerminalName::VsCode,
            Some("vscode"),
            Some("1.86.0"),
            None,
            None,
        ),
        "vscode/1.86.0",
        "vscode_term_program",
    );
}

#[test]
fn detects_warp_terminal() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "WarpTerminal")
            .with_var("TERM_PROGRAM_VERSION", "v0.2025.12.10.08.12.stable_03"),
        terminal_info(
            TerminalName::WarpTerminal,
            Some("WarpTerminal"),
            Some("v0.2025.12.10.08.12.stable_03"),
            None,
            None,
        ),
        "WarpTerminal/v0.2025.12.10.08.12.stable_03",
        "warp_term_program",
    );
}

#[test]
fn detects_tmux_multiplexer() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TMUX", "/tmp/tmux-1000/default,123,0")
            .with_var("TERM_PROGRAM", "tmux")
            .with_tmux_client_info(Some("xterm-256color"), Some("screen-256color")),
        terminal_info(
            TerminalName::Unknown,
            Some("xterm-256color"),
            None,
            Some("screen-256color"),
            Some(Multiplexer::Tmux {
                version: None,
                pane: None,
            }),
        ),
        "xterm-256color",
        "tmux_multiplexer",
    );
}

#[test]
fn detects_zellij_multiplexer() {
    let env = FakeEnvironment::new().with_var("ZELLIJ", "1");
    let terminal = detect_terminal_info_from_env(&env);
    assert_eq!(
        terminal,
        TerminalInfo {
            name: TerminalName::Unknown,
            term_program: None,
            version: None,
            term: None,
            multiplexer: Some(Multiplexer::Zellij { pane: None }),
        },
        "zellij_multiplexer"
    );
}

#[test]
fn behind_tmux_covers_local_and_upstream_tmux() {
    let local = detect_terminal_info_from_env(
        &FakeEnvironment::new().with_var("TMUX", "/tmp/tmux-1000/default,123,0"),
    );
    assert!(local.in_tmux());
    assert!(local.behind_tmux());

    let upstream =
        detect_terminal_info_from_env(&FakeEnvironment::new().with_var("TERM", "tmux-256color"));
    assert!(!upstream.in_tmux());
    assert!(upstream.behind_tmux());

    let plain =
        detect_terminal_info_from_env(&FakeEnvironment::new().with_var("TERM", "xterm-256color"));
    assert!(!plain.behind_tmux());
}

#[test]
fn detects_tmux_client_termtype() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TMUX", "/tmp/tmux-1000/default,123,0")
            .with_var("TERM_PROGRAM", "tmux")
            .with_tmux_client_info(Some("WezTerm"), None),
        terminal_info(
            TerminalName::WezTerm,
            Some("WezTerm"),
            None,
            None,
            Some(Multiplexer::Tmux {
                version: None,
                pane: None,
            }),
        ),
        "WezTerm",
        "tmux_client_termtype",
    );
}

#[test]
fn detects_tmux_client_termname() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TMUX", "/tmp/tmux-1000/default,123,0")
            .with_var("TERM_PROGRAM", "tmux")
            .with_tmux_client_info(None, Some("xterm-256color")),
        terminal_info(
            TerminalName::Unknown,
            None,
            None,
            Some("xterm-256color"),
            Some(Multiplexer::Tmux {
                version: None,
                pane: None,
            }),
        ),
        "xterm-256color",
        "tmux_client_termname",
    );
}

#[test]
fn detects_tmux_term_program_uses_client_termtype() {
    assert_detects(
        &FakeEnvironment::new()
            .with_var("TMUX", "/tmp/tmux-1000/default,123,0")
            .with_var("TERM_PROGRAM", "tmux")
            .with_var("TERM_PROGRAM_VERSION", "3.6a")
            .with_tmux_client_info(Some("ghostty 1.2.3"), Some("xterm-ghostty")),
        terminal_info(
            TerminalName::Ghostty,
            Some("ghostty"),
            Some("1.2.3"),
            Some("xterm-ghostty"),
            Some(Multiplexer::Tmux {
                version: Some("3.6a".to_string()),
                pane: None,
            }),
        ),
        "ghostty/1.2.3",
        "tmux_term_program_client_termtype",
    );
}

#[test]
fn detects_wezterm() {
    assert_detects(
        &FakeEnvironment::new().with_var("WEZTERM_VERSION", "2024.2"),
        terminal_info(TerminalName::WezTerm, None, Some("2024.2"), None, None),
        "WezTerm/2024.2",
        "wezterm_version",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "WezTerm")
            .with_var("TERM_PROGRAM_VERSION", "2024.2"),
        terminal_info(
            TerminalName::WezTerm,
            Some("WezTerm"),
            Some("2024.2"),
            None,
            None,
        ),
        "WezTerm/2024.2",
        "wezterm_term_program",
    );

    for term in ["wezterm", "wezterm-mux"] {
        let terminal =
            detect_terminal_info_from_env(&FakeEnvironment::new().with_var("TERM", term));
        assert_eq!(
            terminal,
            terminal_info(TerminalName::WezTerm, None, None, None, None),
            "wezterm_term_{term}"
        );
    }

    assert_detects(
        &FakeEnvironment::new().with_var("WEZTERM_VERSION", ""),
        terminal_info(TerminalName::WezTerm, None, None, None, None),
        "WezTerm",
        "wezterm_empty",
    );
}

#[test]
fn detects_kitty() {
    assert_detects(
        &FakeEnvironment::new().with_var("KITTY_WINDOW_ID", "1"),
        terminal_info(TerminalName::Kitty, None, None, None, None),
        "kitty",
        "kitty_window_id",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "kitty")
            .with_var("TERM_PROGRAM_VERSION", "0.30.1"),
        terminal_info(
            TerminalName::Kitty,
            Some("kitty"),
            Some("0.30.1"),
            None,
            None,
        ),
        "kitty/0.30.1",
        "kitty_term_program",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM", "xterm-kitty")
            .with_var("ALACRITTY_SOCKET", "/tmp/alacritty"),
        terminal_info(TerminalName::Kitty, None, None, None, None),
        "kitty",
        "kitty_term_over_alacritty",
    );
}

#[test]
fn detects_alacritty() {
    assert_detects(
        &FakeEnvironment::new().with_var("ALACRITTY_SOCKET", "/tmp/alacritty"),
        terminal_info(TerminalName::Alacritty, None, None, None, None),
        "Alacritty",
        "alacritty_socket",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "Alacritty")
            .with_var("TERM_PROGRAM_VERSION", "0.13.2"),
        terminal_info(
            TerminalName::Alacritty,
            Some("Alacritty"),
            Some("0.13.2"),
            None,
            None,
        ),
        "Alacritty/0.13.2",
        "alacritty_term_program",
    );

    assert_detects(
        &FakeEnvironment::new().with_var("TERM", "alacritty"),
        terminal_info(TerminalName::Alacritty, None, None, None, None),
        "Alacritty",
        "alacritty_term",
    );
}

#[test]
fn detects_konsole() {
    assert_detects(
        &FakeEnvironment::new().with_var("KONSOLE_VERSION", "230800"),
        terminal_info(TerminalName::Konsole, None, Some("230800"), None, None),
        "Konsole/230800",
        "konsole_version",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "Konsole")
            .with_var("TERM_PROGRAM_VERSION", "230800"),
        terminal_info(
            TerminalName::Konsole,
            Some("Konsole"),
            Some("230800"),
            None,
            None,
        ),
        "Konsole/230800",
        "konsole_term_program",
    );

    assert_detects(
        &FakeEnvironment::new().with_var("KONSOLE_VERSION", ""),
        terminal_info(TerminalName::Konsole, None, None, None, None),
        "Konsole",
        "konsole_empty",
    );
}

#[test]
fn detects_gnome_terminal() {
    assert_detects(
        &FakeEnvironment::new().with_var("GNOME_TERMINAL_SCREEN", "1"),
        terminal_info(TerminalName::GnomeTerminal, None, None, None, None),
        "gnome-terminal",
        "gnome_terminal_screen",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "gnome-terminal")
            .with_var("TERM_PROGRAM_VERSION", "3.50"),
        terminal_info(
            TerminalName::GnomeTerminal,
            Some("gnome-terminal"),
            Some("3.50"),
            None,
            None,
        ),
        "gnome-terminal/3.50",
        "gnome_terminal_term_program",
    );
}

#[test]
fn detects_vte() {
    assert_detects(
        &FakeEnvironment::new().with_var("VTE_VERSION", "7000"),
        terminal_info(TerminalName::Vte, None, Some("7000"), None, None),
        "VTE/7000",
        "vte_version",
    );

    assert_detects(
        &FakeEnvironment::new()
            .with_var("TERM_PROGRAM", "VTE")
            .with_var("TERM_PROGRAM_VERSION", "7000"),
        terminal_info(TerminalName::Vte, Some("VTE"), Some("7000"), None, None),
        "VTE/7000",
        "vte_term_program",
    );

    assert_detects(
        &FakeEnvironment::new().with_var("VTE_VERSION", ""),
        terminal_info(TerminalName::Vte, None, None, None, None),
        "VTE",
        "vte_empty",
    );
}

#[test]
fn detects_term_fallbacks() {
    assert_detects(
        &FakeEnvironment::new().with_var("TERM", "xterm-256color"),
        terminal_info(
            TerminalName::Unknown,
            None,
            None,
            Some("xterm-256color"),
            None,
        ),
        "xterm-256color",
        "term_fallback",
    );

    assert_detects(
        &FakeEnvironment::new().with_var("TERM", "dumb"),
        terminal_info(TerminalName::Dumb, None, None, Some("dumb"), None),
        "dumb",
        "dumb_term",
    );

    assert_detects(
        &FakeEnvironment::new(),
        terminal_info(TerminalName::Unknown, None, None, None, None),
        "unknown",
        "unknown",
    );
}
