//! `mcp.json`: the MCP servers a session starts.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// A server started as a child process that speaks MCP on its standard
/// input and output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    /// Part of the names of the server's tools.
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Added to the environment the server inherits.
    pub env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    servers: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stdio {
    transport: Option<String>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 24
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn server(name: &str, value: Value) -> Result<ServerConfig, String> {
    if !valid_name(name) {
        return Err("the name has to match [a-z][a-z0-9_]{0,23}".into());
    }
    if value.get("url").is_some() {
        return Err("only stdio servers are supported".into());
    }
    let entry: Stdio = serde_json::from_value(value).map_err(|cause| cause.to_string())?;
    if entry
        .transport
        .is_some_and(|transport| transport != "stdio")
    {
        return Err("only stdio servers are supported".into());
    }
    if entry.command.trim().is_empty() {
        return Err("the command is empty".into());
    }
    Ok(ServerConfig {
        name: name.to_string(),
        command: entry.command,
        args: entry.args,
        env: entry.env,
    })
}

/// The usable servers of `{"servers": {"<name>": {"command": ..., "args":
/// [...], "env": {...}}}}`, and what is wrong with the rest. A missing file
/// configures nothing.
pub fn read_config(path: &Path) -> (Vec<ServerConfig>, Vec<String>) {
    let text = match fs::metadata(path) {
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Ok(metadata) if metadata.len() > MAX_CONFIG_BYTES => {
            Err(format!("more than {MAX_CONFIG_BYTES} bytes"))
        }
        _ => fs::read_to_string(path).map_err(|cause| cause.to_string()),
    };
    let file = text
        .and_then(|text| serde_json::from_str::<File>(&text).map_err(|cause| cause.to_string()));
    let file = match file {
        Ok(file) => file,
        Err(reason) => return (Vec::new(), vec![format!("{}: {reason}", path.display())]),
    };
    let mut servers = Vec::new();
    let mut problems = Vec::new();
    for (name, value) in file.servers {
        match server(&name, value) {
            Ok(server) => servers.push(server),
            Err(reason) => problems.push(format!("MCP server {name}: {reason}")),
        }
    }
    (servers, problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(content: &str) -> (Vec<ServerConfig>, Vec<String>) {
        let path = std::env::temp_dir().join(mindcode_core::new_id("mcp-config"));
        fs::write(&path, content).unwrap();
        let read = read_config(&path);
        fs::remove_file(&path).unwrap();
        read
    }

    #[test]
    fn usable_servers_are_kept_and_the_rest_is_reported() {
        let config = json!({"servers": {
            "files": {"command": "mcp-files", "args": ["--root", "."], "env": {"MODE": "ro"}},
            "plain": {"transport": "stdio", "command": "plain"},
            "remote": {"url": "https://example.test/mcp", "bearer_token_env": "TOKEN"},
            "sse": {"transport": "sse", "command": "x"},
            "Bad-Name": {"command": "x"},
            "typo": {"command": "x", "arg": []},
            "blank": {"command": " "},
            "nothing": {},
        }});
        let (servers, problems) = read(&config.to_string());
        assert_eq!(
            servers,
            [
                ServerConfig {
                    name: "files".into(),
                    command: "mcp-files".into(),
                    args: vec!["--root".into(), ".".into()],
                    env: BTreeMap::from([("MODE".into(), "ro".into())]),
                },
                ServerConfig {
                    name: "plain".into(),
                    command: "plain".into(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                },
            ]
        );
        let reported: Vec<&str> = problems
            .iter()
            .map(|problem| problem.split(':').next().unwrap())
            .collect();
        assert_eq!(
            reported,
            [
                "MCP server Bad-Name",
                "MCP server blank",
                "MCP server nothing",
                "MCP server remote",
                "MCP server sse",
                "MCP server typo",
            ]
        );
        assert!(problems[3].ends_with("only stdio servers are supported"));
    }

    #[test]
    fn a_missing_file_is_fine_and_a_broken_one_is_reported() {
        let missing = std::env::temp_dir().join(mindcode_core::new_id("mcp-config"));
        assert_eq!(read_config(&missing), (Vec::new(), Vec::new()));
        for broken in ["not json", "{}", "{\"servers\": {}, \"extra\": 1}", "[]"] {
            let (servers, problems) = read(broken);
            assert!(servers.is_empty());
            assert_eq!(problems.len(), 1, "{broken}");
        }
        assert_eq!(read("{\"servers\": {}}"), (Vec::new(), Vec::new()));
    }
}
