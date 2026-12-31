//! The owner gate from the outside: an offline name plays with no account at all, and an
//! ely.by account plays without a Microsoft account that owns Minecraft: Java Edition. Play is
//! no longer refused at the gate on a machine without one: the CLI and the MCP server get past
//! it and stop only at the version that is not prepared yet.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const REFUSED: &str = "Sign in with a Microsoft account that owns Minecraft: Java Edition to play.";
const NOT_PREPARED: &str = "is not prepared yet";
/// session.ely.by's answer for ElyPlayer: a slim skin and a cape, as base64 JSON.
const ELY_TEXTURES: &str = "eyJ0ZXh0dXJlcyI6eyJTS0lOIjp7InVybCI6Imh0dHA6Ly90ZXh0dXJlcy5lbHkuYnkvc2tpbi9hYmMiLCJtZXRhZGF0YSI6eyJtb2RlbCI6InNsaW0ifX0sIkNBUEUiOnsidXJsIjoiaHR0cDovL3RleHR1cmVzLmVseS5ieS9jYXBlL3h5eiJ9fX0=";

/// Fresh homes with one installed (not prepared) version and an offline name, as a player who
/// played offline before the gate has.
fn home(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("horizon-owner-gate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let version = root.join("launcher/versions/v2026.10.27.01");
    std::fs::create_dir_all(&version).unwrap();
    std::fs::write(version.join(".installed"), "").unwrap();
    std::fs::write(
        root.join("launcher/accounts.json"),
        r#"{"accounts":[],"selected":null,"offline":["Builder_1"],"offline_selected":"Builder_1"}"#,
    )
    .unwrap();
    root
}

fn launcher(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_horizon-launcher"));
    cmd.args(args)
        .env("HORIZON_HOME", root.join("game"))
        .env("HORIZON_LAUNCHER_HOME", root.join("launcher"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HORIZON_LAUNCHER_NO_SELF_UPDATE", "1")
        .env("HORIZON_NO_AUDIO", "1")
        .env("HORIZON_TELEMETRY_URL", "off")
        // Memory only: the test never reads the player's keychain.
        .env("HORIZON_NO_KEYCHAIN", "1")
        .env("HORIZON_MSA_CLIENT_ID", "test-client");
    cmd
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn the_cli_lets_an_offline_name_through_the_gate() {
    let root = home("cli");
    let out = launcher(&root, &["play"]).output().unwrap();
    let said = text(&out);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains(NOT_PREPARED), "{said}");
    assert!(!said.contains(REFUSED), "{said}");
    assert!(!root.join("game/sessions").exists());
    let accounts = std::fs::read_to_string(root.join("launcher/accounts.json")).unwrap();
    assert!(accounts.contains("Builder_1"), "{accounts}");
    let out = launcher(&root, &["account", "list"]).output().unwrap();
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("Builder_1") && said.contains("offline"), "{said}");
    assert!(!said.contains("owns Minecraft"), "{said}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_mcp_server_lets_an_offline_name_through_the_gate() {
    let root = home("mcp");
    let mut child = launcher(&root, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"play","arguments":{}}}"#,
    ];
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let reply = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|v| v["id"] == 2)
        .expect("a reply to play");
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let said = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(said.contains(NOT_PREPARED), "{said}");
    assert!(!said.contains(REFUSED), "{said}");
    assert!(!root.join("game/sessions").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// A local authserver.ely.by and session.ely.by: authenticate takes the password "secret",
/// refresh hands out ely-access-2, and the profile has a slim skin and a cape.
fn ely_mock() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (method, path) = (
                parts.next().unwrap_or("").to_owned(),
                parts.next().unwrap_or("").to_owned(),
            );
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((k, v)) = header.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let profile = serde_json::json!({"id": "7a1c0f2e-9b3d-4c5e-8f6a-1b2c3d4e5f60", "name": "ElyPlayer"});
            let (status, answer) = match (method.as_str(), path.as_str()) {
                ("POST", "/auth/authenticate") if body["password"] == "secret" => (200, serde_json::json!({
                    "accessToken": "ely-access-1", "clientToken": body["clientToken"], "selectedProfile": profile,
                })),
                ("POST", "/auth/refresh") => (200, serde_json::json!({
                    "accessToken": "ely-access-2", "clientToken": body["clientToken"], "selectedProfile": profile,
                })),
                ("GET", "/session/profile/7a1c0f2e9b3d4c5e8f6a1b2c3d4e5f60") => (200, serde_json::json!({
                    "id": "7a1c0f2e9b3d4c5e8f6a1b2c3d4e5f60", "name": "ElyPlayer",
                    "properties": [{"name": "textures", "value": ELY_TEXTURES}],
                })),
                _ => (403, serde_json::json!({"error": "ForbiddenOperationException", "errorMessage": "Invalid credentials. Invalid username or password."})),
            };
            let text = answer.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    base
}

#[test]
fn ely_sign_in_saves_the_account_and_plays_without_a_microsoft_owner() {
    let base = ely_mock();
    let root = home("ely");
    std::fs::write(root.join("launcher/accounts.json"), "{}").unwrap();
    let mut child = launcher(&root, &["account", "ely-sign-in", "ely@example.org"])
        .env("HORIZON_ELY_AUTH_ENDPOINT", format!("{base}/auth"))
        .env("HORIZON_ELY_SESSION_ENDPOINT", format!("{base}/session"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"secret\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("Signed in as ElyPlayer (ely.by)."), "{said}");
    let accounts = std::fs::read_to_string(root.join("launcher/accounts.json")).unwrap();
    assert!(
        accounts.contains("\"name\": \"ElyPlayer\"") && accounts.contains("\"kind\": \"elyby\""),
        "{accounts}"
    );
    assert!(
        !accounts.contains("ely-access") && !accounts.contains("secret"),
        "{accounts}"
    );
    let out = launcher(&root, &["account", "list"]).output().unwrap();
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains("ElyPlayer") && said.contains("ely.by"),
        "{said}"
    );
    assert!(!said.contains("owns Minecraft"), "{said}");
    let out = launcher(&root, &["play"])
        .env("HORIZON_ELY_AUTH_ENDPOINT", format!("{base}/auth"))
        .env("HORIZON_ELY_SESSION_ENDPOINT", format!("{base}/session"))
        .output()
        .unwrap();
    let said = text(&out);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains(NOT_PREPARED), "{said}");
    assert!(!said.contains(REFUSED), "{said}");
    let _ = std::fs::remove_dir_all(&root);
}
