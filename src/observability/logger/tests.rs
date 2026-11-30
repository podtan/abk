use super::*;
use std::collections::HashMap;
use tempfile::tempdir;

#[test]
fn test_logger_creation() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");

    let logger = Logger::new(Some(&log_dir), Some("DEBUG"));
    assert!(logger.is_ok());

    let logger = logger.unwrap();
    // Log file should be inside the log directory with timestamped name
    assert!(logger.log_file().starts_with(&log_dir));
    assert_eq!(logger.log_level(), "DEBUG");
}

#[test]
fn test_log_file_creation() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");

    let logger = Logger::new(Some(&log_dir), None).unwrap();
    assert!(logger.log_file().exists());

    let content = std::fs::read_to_string(logger.log_file()).unwrap();
    assert!(content.contains("Agent Interaction Log"));
    assert!(content.contains("Log started:"));
}

#[test]
fn test_log_operations() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let log_path = logger.log_file().to_path_buf();

    // Test session start
    let mut config = HashMap::new();
    config.insert(
        "mode".to_string(),
        serde_json::Value::String("test".to_string()),
    );

    assert!(logger.log_session_start("confirm", &config).is_ok());

    // Test command execution
    assert!(logger
        .log_command_execution(
            "ls -la",
            "total 0\ndrwx 2 user user 4096 Jan 1 00:00 .\n",
            "",
            0,
            "confirm"
        )
        .is_ok());

    // Test completion
    assert!(logger.log_completion("Task completed successfully").is_ok());

    // Verify file contains expected content
    let content = std::fs::read_to_string(&log_path).unwrap();
    assert!(content.contains("Session Started"));
    assert!(content.contains("Command Execution"));
    assert!(content.contains("ls -la"));
    assert!(content.contains("Session Completed"));
}

#[test]
fn test_log_llm_interaction_debug_controls_messages() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let log_path = logger.log_file().to_path_buf();

    // Create sample messages
    let mut messages = Vec::new();
    let mut message = HashMap::new();
    message.insert(
        "role".to_string(),
        serde_json::Value::String("user".to_string()),
    );
    message.insert(
        "content".to_string(),
        serde_json::Value::String("Test message".to_string()),
    );
    messages.push(message);

    // Test with debug mode OFF (default)
    std::env::remove_var("RUST_LOG");
    assert!(logger
        .log_llm_interaction(&messages, "Test response", "gpt-4")
        .is_ok());

    // Check log content for non-debug mode
    let content = std::fs::read_to_string(&log_path).unwrap();
    assert!(content.contains("**Messages:** 1 messages")); // Should have summary
    assert!(!content.contains("```json")); // Should NOT have JSON block
    assert!(content.contains("Test response"));

    // Clear the log for next test
    std::fs::write(
        &log_path,
        "Agent Interaction Log\n\nLog started: Test\n\n",
    )
    .unwrap();

    // Test with debug mode ON
    std::env::set_var("RUST_LOG", "debug");
    assert!(logger
        .log_llm_interaction(&messages, "Test response debug", "gpt-4")
        .is_ok());

    // Check log content for debug mode
    let content = std::fs::read_to_string(&log_path).unwrap();
    assert!(content.contains("```json")); // Should have JSON block in debug
    assert!(content.contains("\"role\": \"user\"")); // Should have actual JSON
    assert!(content.contains("Test response debug"));

    // Clean up
    std::env::remove_var("RUST_LOG");
}

#[test]
fn test_log_compact_tool_call() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let log_path = logger.log_file().to_path_buf();

    let tool_call_json = r#"{"name":"run_command","arguments":{"command":"docker ps"}}"#;

    assert!(logger.log_compact_tool_call(tool_call_json).is_ok());

    // Check log content
    let content = std::fs::read_to_string(&log_path).unwrap();
    assert!(content.contains("### Tool Request"));
    assert!(content.contains(
        r#"**Tool Request (compact):** {"name":"run_command","arguments":{"command":"docker ps"}}"#
    ));
}

// ---------------------------------------------------------------------------
// Secret redaction + log-file privacy (nghr 50681510 class)
// ---------------------------------------------------------------------------

#[test]
fn test_registered_secret_masked_in_log_file() {
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let log_path = logger.log_file().to_path_buf();

    let secret = "a1b2c3d4e5f6g7h8a1b2c3d4e5f6g7h8"; // 32 chars
    register_secret(secret);
    logger
        .append_to_log(&format!("debug echo: runtime_key={secret} end\n"))
        .unwrap();

    let content = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        !content.contains(secret),
        "registered secret must never reach the log file"
    );
    assert!(content.contains("runtime_key=<redacted>"));
}

#[test]
fn test_redact_secrets_longest_first_and_idempotent_registration() {
    let long = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"; // 32
    let short_inside = "AAAAAAAAAAAAAA"; // 14, substring of long
    register_secret(long);
    register_secret(short_inside);
    register_secret(long); // idempotent: a duplicate must not double-mask

    let out = redact_secrets(&format!("x {short_inside} y {long} z"));
    assert_eq!(out, "x <redacted> y <redacted> z");
    // longest-first: masking the short value first would corrupt the
    // long value's occurrence into "<redacted>AAAA…<redacted>" — the
    // long value must mask as ONE <redacted>.
    let mixed = format!("{long}tail{short_inside}");
    assert_eq!(redact_secrets(&mixed), "<redacted>tail<redacted>");
}

#[test]
fn test_short_values_are_not_registered() {
    let before = redact_secrets("short1");
    register_secret("short1"); // 6 chars < 8 → ignored
    assert_eq!(redact_secrets("short1"), before);
}

#[test]
fn test_unregistered_content_passes_through() {
    let sample = "plain diagnostic line 12345";
    assert_eq!(redact_secrets(sample), sample);
}

#[cfg(unix)]
#[test]
fn test_log_file_created_0600() {
    use std::os::unix::fs::PermissionsExt;
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let mode = std::fs::metadata(logger.log_file()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "log files must be owner-only");
}

#[cfg(unix)]
#[test]
fn test_append_heals_preexisting_0664_file() {
    use std::os::unix::fs::PermissionsExt;
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("logs");
    let logger = Logger::new(Some(&log_dir), None).unwrap();
    let log_path = logger.log_file().to_path_buf();
    // simulate a pre-fix world-readable log file
    std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o664)).unwrap();
    logger.append_to_log("heal probe\n").unwrap();
    let mode = std::fs::metadata(&log_path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "append must heal group/world-readable log files");
}

// ---------------------------------------------------------------------------
// The log home law (owner word 2026-11-30): default logs live under the
// user's own ~/.trustee/logs (0700), never a shared /tmp dir.
// ---------------------------------------------------------------------------

#[test]
fn test_default_log_home_is_under_home_trustee_logs() {
    let temp_home = tempdir().unwrap();
    let original_home = std::env::var("HOME").unwrap_or_default();
    std::env::set_var("HOME", temp_home.path().to_str().unwrap());

    let logger = Logger::new(None, None).unwrap();
    let log_file = logger.log_file().to_path_buf();

    std::env::set_var("HOME", original_home); // restore before asserts

    let expected_home = temp_home.path().join(".trustee").join("logs");
    assert!(
        log_file.starts_with(&expected_home),
        "default logs must live under $HOME/.trustee/logs, got {:?}",
        log_file
    );
    assert!(expected_home.exists(), "the default log home must be created");
}

#[cfg(unix)]
#[test]
fn test_default_log_home_is_0700() {
    use std::os::unix::fs::PermissionsExt;
    let temp_home = tempdir().unwrap();
    let original_home = std::env::var("HOME").unwrap_or_default();
    std::env::set_var("HOME", temp_home.path().to_str().unwrap());

    let logger = Logger::new(None, None).unwrap();
    let log_file = logger.log_file().to_path_buf();

    std::env::set_var("HOME", original_home);

    let dir = log_file.parent().unwrap();
    let mode = std::fs::metadata(dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "the default log home must be owner-only");
}

#[cfg(unix)]
#[test]
fn test_explicit_log_dir_mode_is_respected() {
    use std::os::unix::fs::PermissionsExt;
    let temp_dir = tempdir().unwrap();
    let log_dir = temp_dir.path().join("mylogs");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o750)).unwrap();

    let logger = Logger::new(Some(&log_dir), None).unwrap();
    assert!(logger.log_file().starts_with(&log_dir));
    // an explicit dir is the caller's property — the logger must not
    // re-permission it (only the DEFAULT home is enforced 0700)
    let mode = std::fs::metadata(&log_dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750, "explicit log dirs keep their mode");
}
