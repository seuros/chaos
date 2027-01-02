//! Subprocess coverage for custom CA behavior that must build a real HTTP client.
//!
//! These tests intentionally run through `custom_ca_probe` and
//! the rustls config probe instead of calling the helper in-process. The
//! detailed explanation of what "hermetic" means here lives in `chaos_client::custom_ca`; these
//! tests add the process-level half of that contract by scrubbing inherited CA environment
//! variables before each subprocess launch. They still stop at client construction: the
//! assertions here cover CA file selection, PEM parsing, and user-facing errors, not a full TLS
//! handshake.

use chaos_which::cargo_bin;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const SSL_CERT_FILE_ENV: &str = "SSL_CERT_FILE";

const TEST_CERT_1: &str = include_str!("fixtures/test-ca.pem");
const TEST_CERT_2: &str = include_str!("fixtures/test-intermediate.pem");
const TRUSTED_TEST_CERT: &str = include_str!("fixtures/test-ca-trusted.pem");

fn write_cert_file(temp_dir: &TempDir, name: &str, contents: &str) -> std::path::PathBuf {
    let path = temp_dir.path().join(name);
    fs::write(&path, contents).unwrap_or_else(|error| {
        panic!("write cert fixture failed for {}: {error}", path.display())
    });
    path
}

fn run_probe(envs: &[(&str, &Path)]) -> std::process::Output {
    let mut cmd = Command::new(
        cargo_bin("custom_ca_probe")
            .unwrap_or_else(|error| panic!("failed to locate custom_ca_probe: {error}")),
    );
    // `Command` inherits the parent environment by default, so scrub CA-related variables first or
    // these tests can accidentally pass/fail based on the developer shell or CI runner.
    cmd.env_remove(SSL_CERT_FILE_ENV);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output()
        .unwrap_or_else(|error| panic!("failed to run custom_ca_probe: {error}"))
}

fn probe_with_cert_file(name: &str, contents: &str) -> std::process::Output {
    let temp_dir = TempDir::new().expect("tempdir");
    let cert_path = write_cert_file(&temp_dir, name, contents);
    run_probe(&[(SSL_CERT_FILE_ENV, cert_path.as_path())])
}

fn assert_probe_succeeded(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "custom_ca_probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn uses_ssl_cert_file() {
    let output = probe_with_cert_file("ca.pem", TEST_CERT_1);

    assert_probe_succeeded(&output);
}

#[test]
fn handles_multi_certificate_bundle() {
    let bundle = format!("{TEST_CERT_1}\n{TEST_CERT_2}");
    let output = probe_with_cert_file("bundle.pem", &bundle);

    assert_probe_succeeded(&output);
}

#[test]
fn rejects_empty_pem_file_with_hint() {
    let output = probe_with_cert_file("empty.pem", "");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no certificates found in PEM file"));
    assert!(stderr.contains("SSL_CERT_FILE"));
}

#[test]
fn rejects_malformed_pem_with_hint() {
    let output = probe_with_cert_file("malformed.pem", "-----BEGIN CERTIFICATE-----\nMIIBroken");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("failed to parse PEM file"));
    assert!(stderr.contains("SSL_CERT_FILE"));
}

#[test]
fn accepts_openssl_trusted_certificate() {
    let output = probe_with_cert_file("trusted.pem", TRUSTED_TEST_CERT);

    assert_probe_succeeded(&output);
}

#[test]
fn accepts_bundle_with_crl() {
    let crl = "-----BEGIN X509 CRL-----\nMIIC\n-----END X509 CRL-----";
    let bundle = format!("{TEST_CERT_1}\n{crl}");
    let output = probe_with_cert_file("bundle_crl.pem", &bundle);

    assert_probe_succeeded(&output);
}
