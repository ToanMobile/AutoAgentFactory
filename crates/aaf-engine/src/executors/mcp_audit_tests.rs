#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;

use serde_json::json;

use super::{MAX_MCP_JSON_BYTES, McpTransport, inspect_mcp_servers};

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn inspect_mcp_servers_absent_returns_clean_not_present() {
    let tmp = tempfile::tempdir().unwrap();
    let report = inspect_mcp_servers(tmp.path()).unwrap();
    assert!(!report.present);
    assert!(report.servers.is_empty());
    assert!(!report.has_warnings());
    assert_eq!(report.total_warnings(), 0);
}

#[test]
fn inspect_mcp_servers_clean_config_with_env_placeholders_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = json!({
        "mcpServers": {
            "local-tools": {
                "command": "npx",
                "args": ["-y", "@example/mcp-server"],
                "env": {
                    "ANTHROPIC_API_KEY": "${ANTHROPIC_API_KEY}",
                    "GITHUB_TOKEN": "${env:GITHUB_TOKEN}",
                    "LOG_LEVEL": "info"
                }
            },
            "remote-api": {
                "type": "http",
                "url": "https://mcp.example.com/v1",
                "headers": {
                    "Authorization": "Bearer ${MCP_AUTH_TOKEN}",
                    "X-Api-Key": "${MCP_API_KEY}",
                    "Accept": "application/json"
                }
            }
        }
    });
    write_file(tmp.path(), ".mcp.json", &cfg.to_string());

    let report = inspect_mcp_servers(tmp.path()).unwrap();
    assert!(report.present);
    assert_eq!(report.servers.len(), 2);
    assert!(!report.has_warnings(), "{:?}", report.servers);

    let local = &report.servers[0];
    assert_eq!(local.name, "local-tools");
    assert_eq!(local.transport, McpTransport::Stdio);
    assert_eq!(local.command_or_url, "npx");
    assert_eq!(
        local.env_keys,
        vec!["ANTHROPIC_API_KEY", "GITHUB_TOKEN", "LOG_LEVEL"]
    );

    let remote = &report.servers[1];
    assert_eq!(remote.name, "remote-api");
    assert_eq!(remote.transport, McpTransport::Http);
    assert_eq!(remote.command_or_url, "https://mcp.example.com/v1");
}

#[test]
fn inspect_mcp_servers_flags_inline_secrets_without_echoing_raw_values() {
    let tmp = tempfile::tempdir().unwrap();
    // Assemble fake credentials from fragments so static scanners never flag test source.
    let ant_secret = ["sk-", "ant-api03-testsecret987654"].concat();
    let gh_secret = ["ghp_", "TestTokenValue1234567890"].concat();
    let plain_api_key = "plaintext-secret-value-42";
    let url_pass = "superSecretUrlPass99";
    let url_with_creds = format!("https://alice:{url_pass}@mcp.example.com/sse");

    let cfg = json!({
        "mcpServers": {
            "leaky-stdio": {
                "command": "node",
                "args": ["server.js"],
                "env": {
                    "CUSTOM_VAR": ant_secret,
                    "API_KEY": plain_api_key
                }
            },
            "leaky-sse": {
                "url": url_with_creds,
                "headers": {
                    "X-Custom": gh_secret
                }
            }
        }
    });
    write_file(tmp.path(), ".mcp.json", &cfg.to_string());

    let report = inspect_mcp_servers(tmp.path()).unwrap();
    assert!(report.present);
    assert!(report.has_warnings());
    assert_eq!(report.total_warnings(), 4);

    let stdio = report
        .servers
        .iter()
        .find(|s| s.name == "leaky-stdio")
        .unwrap();
    assert_eq!(stdio.inline_secret_warnings.len(), 2);

    let sse = report
        .servers
        .iter()
        .find(|s| s.name == "leaky-sse")
        .unwrap();
    assert_eq!(sse.transport, McpTransport::Sse);
    assert!(sse.command_or_url.contains("[REDACTED]"));
    assert!(!sse.command_or_url.contains(url_pass));
    assert_eq!(sse.inline_secret_warnings.len(), 2);

    let serialized = serde_json::to_string(&report).unwrap();
    for secret in [
        &ant_secret,
        &gh_secret,
        &plain_api_key.to_string(),
        &url_pass.to_string(),
    ] {
        assert!(
            !serialized.contains(secret.as_str()),
            "raw secret leaked into audit report: {serialized}"
        );
    }
}

#[test]
fn inspect_mcp_servers_rejects_malformed_json_and_oversized_files() {
    // Malformed JSON
    let tmp1 = tempfile::tempdir().unwrap();
    write_file(tmp1.path(), ".mcp.json", "{not valid json");
    let err = inspect_mcp_servers(tmp1.path()).unwrap_err();
    assert!(err.contains("malformed .mcp.json"), "{err}");

    // Wrong mcpServers type
    let tmp2 = tempfile::tempdir().unwrap();
    write_file(tmp2.path(), ".mcp.json", r#"{"mcpServers": []}"#);
    let err = inspect_mcp_servers(tmp2.path()).unwrap_err();
    assert!(err.contains("mcpServers"), "{err}");

    // Oversized (> 1 MiB)
    let tmp3 = tempfile::tempdir().unwrap();
    let big = " ".repeat(MAX_MCP_JSON_BYTES + 16);
    write_file(tmp3.path(), ".mcp.json", &big);
    let err = inspect_mcp_servers(tmp3.path()).unwrap_err();
    assert!(err.contains("exceeds maximum"), "{err}");
}

#[cfg(unix)]
#[test]
fn inspect_mcp_servers_rejects_symlink() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("real.mcp.json");
    fs::write(&outside, r#"{"mcpServers": {}}"#).unwrap();
    symlink(&outside, tmp.path().join(".mcp.json")).unwrap();

    let err = inspect_mcp_servers(tmp.path()).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
}
