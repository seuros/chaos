use crate::shell::ShellType;

use super::*;
use chaos_test_support::test_path_buf;
use pretty_assertions::assert_eq;

fn fake_shell() -> Shell {
    Shell {
        shell_type: ShellType::Bash,
        shell_path: PathBuf::from("/bin/bash"),
        version: None,
        shell_environment: crate::shell::empty_shell_environment_receiver(),
    }
}

#[test]
fn serialize_workspace_write_environment_context() {
    let cwd = test_path_buf("/repo");
    let context = EnvironmentContext::new(
        Some(cwd.clone()),
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        None,
    );

    let expected = format!(
        r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <cwd>{cwd}</cwd>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#,
        cwd = cwd.display(),
    );

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_environment_context_with_network() {
    let network = NetworkContext {
        allowed_domains: vec!["api.example.com".to_string(), "*.openai.com".to_string()],
        denied_domains: vec!["blocked.example.com".to_string()],
    };
    let context = EnvironmentContext::new(
        Some(test_path_buf("/repo")),
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        Some(network),
        None,
    );

    let expected = format!(
        r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <cwd>{}</cwd>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
  <network enabled="true">
    <allowed>api.example.com</allowed>
    <allowed>*.openai.com</allowed>
    <denied>blocked.example.com</denied>
  </network>
</environment_context>"#,
        test_path_buf("/repo").display()
    );

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_read_only_environment_context() {
    let context = EnvironmentContext::new(
        None,
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        None,
    );

    let expected = r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#;

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_external_sandbox_environment_context() {
    let context = EnvironmentContext::new(
        None,
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        None,
    );

    let expected = r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#;

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_external_sandbox_with_restricted_network_environment_context() {
    let context = EnvironmentContext::new(
        None,
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        None,
    );

    let expected = r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#;

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_full_access_environment_context() {
    let context = EnvironmentContext::new(
        None,
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        None,
    );

    let expected = r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#;

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn equals_except_shell_compares_cwd() {
    let context1 = EnvironmentContext::new(
        Some(PathBuf::from("/repo")),
        fake_shell(),
        None,
        None,
        None,
        None,
    );
    let context2 = EnvironmentContext::new(
        Some(PathBuf::from("/repo")),
        fake_shell(),
        None,
        None,
        None,
        None,
    );
    assert!(context1.equals_except_shell(&context2));
}

#[test]
fn equals_except_shell_compares_cwd_differences() {
    let context1 = EnvironmentContext::new(
        Some(PathBuf::from("/repo1")),
        fake_shell(),
        None,
        None,
        None,
        None,
    );
    let context2 = EnvironmentContext::new(
        Some(PathBuf::from("/repo2")),
        fake_shell(),
        None,
        None,
        None,
        None,
    );

    assert!(!context1.equals_except_shell(&context2));
}

#[test]
fn equals_except_shell_ignores_shell() {
    let context1 = EnvironmentContext::new(
        Some(PathBuf::from("/repo")),
        Shell {
            shell_type: ShellType::Bash,
            shell_path: "/bin/bash".into(),
            version: None,
            shell_environment: crate::shell::empty_shell_environment_receiver(),
        },
        None,
        None,
        None,
        None,
    );
    let context2 = EnvironmentContext::new(
        Some(PathBuf::from("/repo")),
        Shell {
            shell_type: ShellType::Zsh,
            shell_path: "/bin/zsh".into(),
            version: None,
            shell_environment: crate::shell::empty_shell_environment_receiver(),
        },
        None,
        None,
        None,
        None,
    );

    assert!(context1.equals_except_shell(&context2));
}

#[test]
fn serialize_environment_context_with_subagents() {
    let context = EnvironmentContext::new(
        Some(test_path_buf("/repo")),
        fake_shell(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        None,
        Some("- agent-1: atlas\n- agent-2".to_string()),
    );

    let expected = format!(
        r#"<environment_context>
  <shell name="bash" path="/bin/bash"/>
  <cwd>{}</cwd>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
  <subagents><![CDATA[- agent-1: atlas
- agent-2]]></subagents>
</environment_context>"#,
        test_path_buf("/repo").display()
    );

    assert_eq!(context.serialize_to_xml(), expected);
}

#[test]
fn serialize_freebsd_current_platform_and_escape_environment_values() {
    let mut context = EnvironmentContext::new(
        Some(PathBuf::from("/repo & <work>")),
        fake_shell(),
        None,
        None,
        None,
        None,
    );
    context.platform = Some(PlatformContext {
        os: "freebsd".to_string(),
        os_version: Some("16-CURRENT".to_string()),
        kernel: "freebsd".to_string(),
        kernel_release: Some("16-CURRENT".to_string()),
        arch: "aarch64".to_string(),
        distribution: None,
    });
    context.shell.shell_path = PathBuf::from("/shells/bash & \"custom\"");
    assert_eq!(
        context.serialize_to_xml(),
        r#"<environment_context>
  <platform>
    <os>freebsd</os>
    <os_version>16-CURRENT</os_version>
    <kernel>freebsd</kernel>
    <kernel_release>16-CURRENT</kernel_release>
    <arch>aarch64</arch>
  </platform>
  <shell name="bash" path="/shells/bash &amp; &quot;custom&quot;"/>
  <cwd>/repo &amp; &lt;work&gt;</cwd>
</environment_context>"#
    );

    context.platform = Some(PlatformContext {
        os: "linux".to_string(),
        os_version: None,
        kernel: "linux".to_string(),
        kernel_release: None,
        arch: "x86_64".to_string(),
        distribution: Some(platform::DistributionContext {
            name: "ubuntu".to_string(),
            version: Some("24.04".to_string()),
        }),
    });
    let xml = context.serialize_to_xml();
    assert!(xml.contains(r#"<distribution name="ubuntu" version="24.04"/>"#));
    assert!(!xml.contains("<os_version>"));
    assert!(!xml.contains("<kernel_release>"));
}

#[test]
fn serialize_shell_version() {
    let mut shell = fake_shell();
    shell.version = Some("5.2.37".to_string());
    let context = EnvironmentContext::new(None, shell, None, None, None, None);

    assert_eq!(
        context.serialize_to_xml(),
        r#"<environment_context>
  <shell name="bash" version="5.2.37" path="/bin/bash"/>
</environment_context>"#
    );
}
