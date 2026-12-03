#[test]
fn dind_image_supervisor_is_owned_and_fail_closed() {
    let output = std::process::Command::new("python3")
        .arg("-B")
        .env("BRUH_GUEST_SOCKET", bruh_sandbox_api::GUEST_SOCKET)
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bootstrap_test.py"
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
