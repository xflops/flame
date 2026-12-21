/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

#[test]
fn discover_and_validate_tools_without_connecting_to_flame() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_flmmcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    {
        let mut request = |id: Option<u32>, method: &str, params: Value| {
            let mut message = json!({"jsonrpc":"2.0", "method":method, "params":params});
            if let Some(id) = id {
                message["id"] = json!(id);
            }
            writeln!(child.stdin.as_mut().unwrap(), "{message}").unwrap();
            let Some(id) = id else { return Value::Null };
            let response: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(response["id"], id);
            response["result"].clone()
        };
        let init = request(
            Some(1),
            "initialize",
            json!({
                "protocolVersion":"2025-06-18", "capabilities":{},
                "clientInfo":{"name":"test","version":"1"}
            }),
        );
        assert_eq!(init["serverInfo"]["name"], "flmmcp");
        request(None, "notifications/initialized", json!({}));
        let tools = request(Some(2), "tools/list", json!({}));
        let mut names: Vec<_> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "close_sandbox",
                "create_sandbox",
                "download_file",
                "execute",
                "get_result",
                "open_sandbox",
                "submit",
                "upload_file"
            ]
        );
        let execute = request(
            Some(3),
            "tools/call",
            json!({"name":"execute","arguments":{"code":"pwd"}}),
        );
        assert_eq!(execute["isError"], true);
        let upload = request(
            Some(4),
            "tools/call",
            json!({"name":"upload_file","arguments":{"local":"a","remote":"b"}}),
        );
        assert_eq!(upload["isError"], true);
        let close = request(
            Some(5),
            "tools/call",
            json!({"name":"close_sandbox","arguments":{}}),
        );
        assert_eq!(close["isError"], false);
        let open = request(
            Some(6),
            "tools/call",
            json!({"name":"open_sandbox","arguments":{"session_id":" "}}),
        );
        assert_eq!(open["isError"], true);
        assert_eq!(open["content"][0]["text"], "session_id is required");
    }
    assert!(child.wait().unwrap().success());
}
