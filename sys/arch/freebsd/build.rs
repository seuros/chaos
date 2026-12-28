fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("freebsd") {
        return Ok(());
    }
    for path in [
        "src",
        "fingerprint.sh",
        "kmod/mac_gulag.c",
        "kmod/label_slot.h",
        "kmod/policy_text.h",
        "kmod/socket_policy.h",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let output = std::process::Command::new("sh")
        .arg("fingerprint.sh")
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "GULAG fingerprint failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let id = std::str::from_utf8(&output.stdout)?.trim();
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected a 64-digit hexadecimal GULAG fingerprint".into());
    }
    println!("cargo:rustc-env=GULAG_BUILD_ID={id}");
    Ok(())
}
