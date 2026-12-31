//! The sign-in chain against a local mock of the Microsoft, Xbox Live and Minecraft endpoints
//! (recorded response shapes, mock tokens only), and the keychain abstraction in memory.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

const UUID: &str = "069a79f444e94726a5befca90e38aaf5";
/// The ely.by account the mock signs in: its UUID (dashed in ely.by's answers) and name.
const ELY_UUID: &str = "7a1c0f2e9b3d4c5e8f6a1b2c3d4e5f60";
const ELY_PASSWORD: &str = "secret";
/// The textures property session.ely.by answers with (a slim skin and a cape), base64 JSON.
const ELY_TEXTURES: &str = "eyJ0ZXh0dXJlcyI6eyJTS0lOIjp7InVybCI6Imh0dHA6Ly90ZXh0dXJlcy5lbHkuYnkvc2tpbi9hYmMiLCJtZXRhZGF0YSI6eyJtb2RlbCI6InNsaW0ifX0sIkNBUEUiOnsidXJsIjoiaHR0cDovL3RleHR1cmVzLmVseS5ieS9jYXBlL3h5eiJ9fX0=";

/// What the mock answers and what it was asked.
#[derive(Default)]
struct Mock {
    /// Polls left before the token endpoint stops saying authorization_pending.
    pending: usize,
    xerr: Option<u64>,
    owns_game: bool,
    no_profile: bool,
    /// ely.by: the account has two-factor on (password + ":123456"), or ely.by refuses to renew.
    ely_2fa: bool,
    ely_refused: bool,
    /// The client token the last ely.by sign-in used (refresh must send the same one).
    ely_client: Option<String>,
    /// Every request: method, path and body.
    log: Vec<(String, String, String)>,
}

fn reply(status: u16, body: Value) -> (u16, String) {
    (status, body.to_string())
}

fn route(mock: &mut Mock, method: &str, path: &str, auth: &str, body: &str) -> (u16, String) {
    let form = |key: &str| {
        body.split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.replace('+', " ").replace("%3A", ":").replace("%20", " "))
    };
    match (method, path) {
        ("POST", "/ms/devicecode") => {
            assert_eq!(form("client_id").as_deref(), Some("test-client"));
            assert_eq!(form("scope").as_deref(), Some(SCOPE));
            reply(
                200,
                json!({"user_code": "ABCD-EFGH", "device_code": "dev-1", "verification_uri": "https://www.microsoft.com/link", "expires_in": 900, "interval": 1}),
            )
        }
        ("POST", "/ms/token") => match form("grant_type").as_deref() {
            Some("urn:ietf:params:oauth:grant-type:device_code") if mock.pending > 0 => {
                mock.pending -= 1;
                reply(400, json!({"error": "authorization_pending"}))
            }
            Some("urn:ietf:params:oauth:grant-type:device_code") => {
                assert_eq!(form("device_code").as_deref(), Some("dev-1"));
                reply(
                    200,
                    json!({"access_token": "ms-access-1", "refresh_token": "ms-refresh-1", "expires_in": 3600}),
                )
            }
            Some("refresh_token") if form("refresh_token").as_deref() == Some("ms-refresh-1") => {
                reply(
                    200,
                    json!({"access_token": "ms-access-2", "refresh_token": "ms-refresh-2"}),
                )
            }
            _ => reply(400, json!({"error": "invalid_grant"})),
        },
        ("POST", "/xbl") => {
            let v: Value = serde_json::from_str(body).unwrap();
            assert!(v["Properties"]["RpsTicket"]
                .as_str()
                .unwrap()
                .starts_with("d=ms-access-"));
            assert_eq!(v["RelyingParty"], "http://auth.xboxlive.com");
            reply(
                200,
                json!({"Token": "xbl-token", "DisplayClaims": {"xui": [{"uhs": "uhs-1"}]}}),
            )
        }
        ("POST", "/xsts") => {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["Properties"]["UserTokens"][0], "xbl-token");
            assert_eq!(v["RelyingParty"], "rp://api.minecraftservices.com/");
            match mock.xerr {
                Some(code) => reply(401, json!({"Identity": "0", "XErr": code, "Message": ""})),
                None => reply(
                    200,
                    json!({"Token": "xsts-token", "DisplayClaims": {"xui": [{"uhs": "uhs-1", "xid": "2535400000000000"}]}}),
                ),
            }
        }
        ("POST", "/mc/authentication/login_with_xbox") => {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["identityToken"], "XBL3.0 x=uhs-1;xsts-token");
            reply(
                200,
                json!({"username": "mock", "access_token": "mc-token", "token_type": "Bearer", "expires_in": 86400}),
            )
        }
        ("GET", "/mc/entitlements/mcstore") => {
            assert_eq!(auth, "Bearer mc-token");
            let items = if mock.owns_game {
                json!([{"name": "product_minecraft", "signature": "x"}, {"name": "game_minecraft", "signature": "x"}])
            } else {
                json!([])
            };
            reply(200, json!({"items": items, "signature": "x", "keyId": "1"}))
        }
        ("GET", "/mc/minecraft/profile") if mock.no_profile => reply(
            404,
            json!({"path": "/minecraft/profile", "errorType": "NOT_FOUND", "error": "NOT_FOUND"}),
        ),
        ("GET", "/mc/minecraft/profile") => reply(
            200,
            json!({
                "id": UUID, "name": "Notch",
                "skins": [{"id": "s1", "state": "ACTIVE", "url": "http://textures.minecraft.net/texture/abc", "variant": "SLIM"}],
                "capes": [{"id": "c1", "state": "INACTIVE", "url": "http://textures.minecraft.net/texture/cape1", "alias": "Migrator"},
                          {"id": "c2", "state": "ACTIVE", "url": "http://textures.minecraft.net/texture/cape2", "alias": "Vanilla"}],
            }),
        ),
        ("POST", "/ely-auth/authenticate") => {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["requestUser"], false);
            let user = v["username"].as_str().unwrap().to_owned();
            assert!(!user.is_empty(), "a login goes with the password");
            let password = v["password"].as_str().unwrap().to_owned();
            let client = v["clientToken"].as_str().unwrap().to_owned();
            assert_eq!(client.len(), 32, "a random client token");
            mock.ely_client = Some(client.clone());
            let want = if mock.ely_2fa {
                format!("{ELY_PASSWORD}:123456")
            } else {
                ELY_PASSWORD.to_owned()
            };
            if password == want {
                reply(
                    200,
                    json!({"accessToken": "ely-access-1", "clientToken": client,
                           "selectedProfile": {"id": "7a1c0f2e-9b3d-4c5e-8f6a-1b2c3d4e5f60", "name": "ElyPlayer"}}),
                )
            } else if mock.ely_2fa && !password.starts_with(&format!("{ELY_PASSWORD}:")) {
                reply(403, json!({"error": "ForbiddenOperationException", "errorMessage": "Account protected with two factor auth."}))
            } else {
                reply(403, json!({"error": "ForbiddenOperationException", "errorMessage": "Invalid credentials. Invalid username or password."}))
            }
        }
        ("POST", "/ely-auth/refresh") => {
            let v: Value = serde_json::from_str(body).unwrap();
            let sent = (v["accessToken"].as_str().unwrap().to_owned(), v["clientToken"].as_str().unwrap().to_owned());
            if !mock.ely_refused && sent == ("ely-access-1".into(), mock.ely_client.clone().unwrap_or_default()) {
                reply(
                    200,
                    json!({"accessToken": "ely-access-2", "clientToken": sent.1,
                           "selectedProfile": {"id": "7a1c0f2e-9b3d-4c5e-8f6a-1b2c3d4e5f60", "name": "ElyPlayer"}}),
                )
            } else {
                reply(403, json!({"error": "ForbiddenOperationException", "errorMessage": "Invalid token."}))
            }
        }
        ("GET", path) if path == format!("/ely-session/profile/{ELY_UUID}") => reply(
            200,
            json!({"id": ELY_UUID, "name": "ElyPlayer",
                   "properties": [{"name": "textures", "value": ELY_TEXTURES}]}),
        ),
        _ => reply(404, json!({"error": "NotFound"})),
    }
}

/// A one-thread HTTP/1.1 server: one request per connection.
fn serve(mock: Arc<Mutex<Mock>>) -> Endpoints {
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
            let (mut length, mut auth) = (0, String::new());
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (k, v) = header.split_once(':').unwrap();
                match k.to_ascii_lowercase().as_str() {
                    "content-length" => length = v.trim().parse().unwrap(),
                    "authorization" => auth = v.trim().to_owned(),
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let (status, text) = {
                let mut m = mock.lock().unwrap();
                m.log.push((method.clone(), path.clone(), body.clone()));
                route(&mut m, &method, &path, &auth, &body)
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    Endpoints {
        microsoft: format!("{base}/ms"),
        xbox_user: format!("{base}/xbl"),
        xsts: format!("{base}/xsts"),
        minecraft: format!("{base}/mc"),
        ely_auth: format!("{base}/ely-auth"),
        ely_session: format!("{base}/ely-session"),
    }
}

fn mock(f: impl FnOnce(&mut Mock)) -> (Arc<Mutex<Mock>>, Endpoints) {
    let mut m = Mock {
        owns_game: true,
        ..Default::default()
    };
    f(&mut m);
    let m = Arc::new(Mutex::new(m));
    let ep = serve(m.clone());
    (m, ep)
}

#[test]
fn the_whole_chain() {
    let (m, ep) = mock(|m| m.pending = 2);
    let code = device_code(&ep, "test-client").unwrap();
    assert_eq!(
        (code.user_code.as_str(), code.verification_uri.as_str()),
        ("ABCD-EFGH", "https://www.microsoft.com/link")
    );
    let ms = wait_for_sign_in(&ep, "test-client", &code, &|| false).unwrap();
    let (account, secrets) = finish_sign_in(&ep, ms).unwrap();
    assert_eq!(
        account,
        Account {
            uuid: UUID.into(),
            name: "Notch".into(),
            kind: Kind::Microsoft,
            skin: Some((
                "http://textures.minecraft.net/texture/abc".into(),
                "slim".into()
            )),
            cape: Some("http://textures.minecraft.net/texture/cape2".into()),
        }
    );
    assert_eq!(secrets.minecraft_token, "mc-token");
    assert_eq!(secrets.xuid.as_deref(), Some("2535400000000000"));
    assert!(secrets.minecraft_expires_at > now() + 80000);
    // Two pending polls, then the token; then Xbox, XSTS, Minecraft, entitlements, profile.
    let paths: Vec<String> = m
        .lock()
        .unwrap()
        .log
        .iter()
        .map(|(_, p, _)| p.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "/ms/devicecode",
            "/ms/token",
            "/ms/token",
            "/ms/token",
            "/xbl",
            "/xsts",
            "/mc/authentication/login_with_xbox",
            "/mc/entitlements/mcstore",
            "/mc/minecraft/profile"
        ]
    );
    assert!(!format!("{secrets:?}").contains("mc-token"));
}

fn notch() -> Account {
    Account {
        uuid: UUID.into(),
        name: "Notch".into(),
        kind: Kind::Microsoft,
        skin: None,
        cape: None,
    }
}

/// A signed-in account's secrets: a token good for two hours, and the last ownership answer.
fn secrets(token: &str, owns: bool) -> Secrets {
    Secrets {
        refresh_token: "ms-refresh-1".into(),
        minecraft_token: token.into(),
        minecraft_expires_at: now() + 7200,
        xuid: None,
        owns,
        ely_access: None,
        ely_client: None,
    }
}

/// Nothing listens there: every request fails as with no network.
fn offline() -> Endpoints {
    Endpoints {
        microsoft: "http://127.0.0.1:9/ms".into(),
        xbox_user: "http://127.0.0.1:9/xbl".into(),
        xsts: "http://127.0.0.1:9/xsts".into(),
        minecraft: "http://127.0.0.1:9/mc".into(),
        ely_auth: "http://127.0.0.1:9/ely-auth".into(),
        ely_session: "http://127.0.0.1:9/ely-session".into(),
    }
}

#[test]
fn refresh_only_when_the_token_runs_out() {
    let (m, ep) = mock(|_| {});
    let Check::Owns(_, kept) = check(
        &ep,
        Some("test-client"),
        &notch(),
        secrets("mc-token", true),
    ) else {
        panic!("owns");
    };
    assert_eq!(kept.refresh_token, "ms-refresh-1");
    // Entitlements and profile only: the token had two hours left.
    assert_eq!(m.lock().unwrap().log.len(), 2);
    let stale = Secrets {
        minecraft_expires_at: now() + 60,
        ..kept.clone()
    };
    let Check::Owns(renewed_account, renewed) = check(&ep, Some("test-client"), &notch(), stale)
    else {
        panic!("owns");
    };
    assert_eq!(
        (
            renewed.refresh_token.as_str(),
            renewed.minecraft_token.as_str()
        ),
        ("ms-refresh-2", "mc-token")
    );
    assert!(renewed_account.skin.is_some());
    let revoked = Secrets {
        refresh_token: "revoked".into(),
        minecraft_expires_at: 0,
        ..kept
    };
    assert!(matches!(
        check(&ep, Some("test-client"), &notch(), revoked),
        Check::NoAnswer(e, s) if e == SIGN_IN_AGAIN && s.owns
    ));
}

/// An accounts.json with Notch signed in and playing, his secrets in `store`.
fn signed_in(store: &MemoryStore, secrets: &Secrets) -> Accounts {
    let mut accounts = Accounts::default();
    accounts.add(store, notch(), secrets).unwrap();
    accounts
}

fn kept(store: &MemoryStore) -> Secrets {
    secrets_in(store, UUID).unwrap()
}

#[test]
fn an_owner_plays_with_a_session() {
    let (_, ep) = mock(|_| {});
    let store = MemoryStore::default();
    let mut accounts = signed_in(&store, &secrets("mc-token", true));
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    let (account, session) = pass.session.unwrap();
    assert_eq!(
        (account.name.as_str(), session.minecraft_token.as_str()),
        ("Notch", "mc-token")
    );
    assert!(pass.owner.is_some() && pass.offline.is_none());
    // The profile as the services have it now (the skin is new).
    assert!(accounts.selected().unwrap().skin.is_some());
}

#[test]
fn a_no_from_the_services_plays_offline_at_once() {
    let (_, ep) = mock(|m| m.owns_game = false);
    let store = MemoryStore::default();
    let mut accounts = signed_in(&store, &secrets("mc-token", true));
    assert!(accounts.has_owner(&store));
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.owner.is_none());
    assert!(pass.offline.unwrap().contains("doesn't own Minecraft"));
    // The answer is kept beside the tokens: offline now, it still says no.
    assert!(!kept(&store).owns && !accounts.has_owner(&store));
    let pass = launch(&offline(), Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.offline.unwrap().contains("Could not reach"));
    assert_eq!(
        NoOwner.to_string(),
        "Sign in with a Microsoft account that owns Minecraft: Java Edition to play."
    );
}

#[test]
fn no_network_never_blocks_a_past_owner() {
    let store = MemoryStore::default();
    let mut accounts = signed_in(&store, &secrets("mc-token", true));
    let pass = launch(&offline(), Some("test-client"), &store, &mut accounts).unwrap();
    // Plays, offline, and says why.
    assert!(pass.session.is_none() && pass.owner.is_none());
    assert!(pass.offline.unwrap().contains("Could not reach"));
    // A token to renew with no network, or a build without sign-in: the same.
    let stale = Secrets {
        minecraft_expires_at: 0,
        ..secrets("mc-token", true)
    };
    let mut accounts = signed_in(&store, &stale);
    assert!(launch(&offline(), Some("test-client"), &store, &mut accounts).is_ok());
    assert!(launch(&offline(), None, &store, &mut accounts).is_ok());
    let mut accounts = signed_in(&store, &secrets("mc-token", false));
    let pass = launch(&offline(), Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.offline.unwrap().contains("Could not reach"));
}

#[test]
fn accounts_from_before_the_gate_owned_the_game_at_sign_in() {
    let old = r#"{"refresh_token":"r","minecraft_token":"t","minecraft_expires_at":1,"xuid":null}"#;
    assert!(serde_json::from_str::<Secrets>(old).unwrap().owns);
}

#[test]
fn a_microsoft_account_that_is_no_longer_signed_in_plays_offline() {
    let (_, ep) = mock(|_| {});
    let store = MemoryStore::default();
    let mut accounts = signed_in(&store, &secrets("mc-token", true));
    accounts.accounts.push(Account {
        uuid: "other".into(),
        name: "Alex".into(),
        kind: Kind::Microsoft,
        skin: None,
        cape: None,
    });
    accounts.selected = Some("other".into());
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.owner.is_none());
    assert_eq!(
        pass.offline.unwrap(),
        "Alex is not signed in on this computer. Sign in again to play online."
    );
}

#[test]
fn offline_names_play_without_an_account() {
    let (m, ep) = mock(|_| {});
    let store = MemoryStore::default();
    let mut accounts = Accounts::default();
    accounts
        .play_as(&store, Player::Offline("Builder_1".into()))
        .unwrap();
    assert_eq!(accounts.offline, ["Builder_1"]);
    assert_eq!(accounts.player(), Player::Offline("Builder_1".into()));
    assert!(!accounts.has_owner(&store));
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.offline.is_none() && pass.owner.is_none());
    assert!(m.lock().unwrap().log.is_empty());
    accounts.play_as(&store, Player::GameName).unwrap();
    let pass = launch(&ep, None, &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.offline.is_none() && pass.owner.is_none());
    assert!(m.lock().unwrap().log.is_empty());
    let mut accounts = signed_in(&store, &secrets("mc-token", true));
    accounts
        .play_as(&store, Player::Offline("Builder_1".into()))
        .unwrap();
    accounts.remove(&store, UUID).unwrap();
    assert_eq!(accounts.offline, ["Builder_1"]);
    assert_eq!(accounts.player(), Player::Offline("Builder_1".into()));
    assert!(!accounts.has_owner(&store));
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.offline.is_none() && pass.owner.is_none());
    assert!(m.lock().unwrap().log.is_empty());
}

#[test]
fn ely_sign_in_plays_with_its_own_session() {
    let (m, ep) = mock(|_| {});
    let store = MemoryStore::default();
    let (account, secrets) = ely::authenticate(&ep, "ely@example.org", ELY_PASSWORD, "").unwrap();
    assert_eq!(
        account,
        Account {
            uuid: ELY_UUID.into(),
            name: "ElyPlayer".into(),
            kind: Kind::ElyBy,
            skin: Some(("http://textures.ely.by/skin/abc".into(), "slim".into())),
            cape: Some("http://textures.ely.by/cape/xyz".into()),
        }
    );
    assert_eq!(secrets.ely_access.as_deref(), Some("ely-access-1"));
    assert!(secrets.ely_client.is_some() && !secrets.owns);
    let mut accounts = Accounts::default();
    accounts.add(&store, account.clone(), &secrets).unwrap();
    assert_eq!(accounts.player(), Player::ElyBy(ELY_UUID.into()));
    assert!(!accounts.has_owner(&store));
    let saved = serde_json::to_string(&accounts).unwrap();
    assert!(saved.contains("\"kind\":\"elyby\"") && !saved.contains("ely-access-1"));
    m.lock().unwrap().log.clear();
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    let (who, session) = pass.session.unwrap();
    assert_eq!(who, account);
    assert_eq!(session.ely_access.as_deref(), Some("ely-access-2"));
    assert!(pass.offline.is_none() && pass.owner.is_none());
    let paths: Vec<String> = m
        .lock()
        .unwrap()
        .log
        .iter()
        .map(|(_, p, _)| p.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "/ely-auth/refresh".to_string(),
            format!("/ely-session/profile/{ELY_UUID}")
        ]
    );
    assert_eq!(
        secrets_in(&store, ELY_UUID).unwrap().ely_access.as_deref(),
        Some("ely-access-2")
    );
    let dir = std::env::temp_dir().join(format!(
        "horizon-launcher-ely-session-{}",
        std::process::id()
    ));
    let path = write_session_file(&dir, &who, &session).unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v,
        json!({"name": "ElyPlayer", "uuid": ELY_UUID, "access_token": "ely-access-2", "user_type": "ely"})
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ely_two_factor_asks_for_the_code_and_takes_it_once() {
    let (_, ep) = mock(|m| m.ely_2fa = true);
    assert_eq!(
        ely::authenticate(&ep, "ely@example.org", ELY_PASSWORD, "").unwrap_err(),
        ely::TWO_FACTOR
    );
    assert_eq!(
        ely::authenticate(&ep, "ely@example.org", ELY_PASSWORD, "000000").unwrap_err(),
        "The two-factor code was not accepted. Check the code in your authenticator app and try again."
    );
    let (account, secrets) =
        ely::authenticate(&ep, "ely@example.org", ELY_PASSWORD, "123456").unwrap();
    assert_eq!(
        (account.name.as_str(), account.kind),
        ("ElyPlayer", Kind::ElyBy)
    );
    assert!(secrets.ely_access.is_some());
}

#[test]
fn ely_refusals_have_messages() {
    let (_, ep) = mock(|_| {});
    assert_eq!(
        ely::authenticate(&ep, "ely@example.org", "wrong", "").unwrap_err(),
        "Wrong ely.by login or password."
    );
    assert!(ely::authenticate(&ep, " ", ELY_PASSWORD, "")
        .unwrap_err()
        .contains("Enter your ely.by login"));
    assert!(ely::authenticate(&ep, "ely@example.org", "", "")
        .unwrap_err()
        .contains("Enter your ely.by password"));
    assert_eq!(
        ely::authenticate(&offline(), "ely@example.org", ELY_PASSWORD, "").unwrap_err(),
        "Could not reach authserver.ely.by. Check your internet connection."
    );
}

#[test]
fn ely_plays_offline_when_its_session_cannot_be_renewed() {
    let (m, ep) = mock(|_| {});
    let store = MemoryStore::default();
    let (account, secrets) = ely::authenticate(&ep, "ely@example.org", ELY_PASSWORD, "").unwrap();
    let mut accounts = Accounts::default();
    accounts.add(&store, account, &secrets).unwrap();
    m.lock().unwrap().ely_refused = true;
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none() && pass.owner.is_none());
    assert_eq!(pass.offline.as_deref(), Some(ely::EXPIRED));
    assert_eq!(
        secrets_in(&store, ELY_UUID).unwrap().ely_access.as_deref(),
        Some("ely-access-1")
    );
    let pass = launch(&offline(), Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none());
    assert_eq!(
        pass.offline.as_deref(),
        Some("Could not reach authserver.ely.by. Check your internet connection.")
    );
    store.delete(ELY_UUID).unwrap();
    let pass = launch(&ep, Some("test-client"), &store, &mut accounts).unwrap();
    assert!(pass.session.is_none());
    assert_eq!(
        pass.offline.as_deref(),
        Some("ElyPlayer is no longer signed in on this computer. Sign in again.")
    );
}

#[test]
fn refusals_have_messages() {
    let tokens = || MsTokens {
        access: "ms-access-1".into(),
        refresh: "r".into(),
    };
    let (_, ep) = mock(|m| m.xerr = Some(2148916233));
    assert!(finish_sign_in(&ep, tokens())
        .unwrap_err()
        .contains("no Xbox profile"));
    let (_, ep) = mock(|m| m.xerr = Some(2148916238));
    assert!(finish_sign_in(&ep, tokens())
        .unwrap_err()
        .contains("child account"));
    let (_, ep) = mock(|m| m.owns_game = false);
    assert_eq!(finish_sign_in(&ep, tokens()).unwrap_err(), DOES_NOT_OWN);
    let (_, ep) = mock(|m| m.no_profile = true);
    assert!(finish_sign_in(&ep, tokens())
        .unwrap_err()
        .contains("no Minecraft profile"));
    assert_eq!(
        oauth_error(&json!({"error": "authorization_declined"})),
        "Sign-in was declined in the browser."
    );
    // Nothing listening: a message, not a URL.
    assert_eq!(
        device_code(&offline(), "x").unwrap_err(),
        "Could not reach Microsoft. Check your internet connection."
    );
}

#[test]
fn cancelling_stops_the_wait() {
    let (_, ep) = mock(|m| m.pending = 100);
    let code = device_code(&ep, "test-client").unwrap();
    assert_eq!(
        wait_for_sign_in(&ep, "test-client", &code, &|| true).unwrap_err(),
        "Sign-in cancelled."
    );
}

#[test]
fn accounts_keep_secrets_in_the_store_only() {
    let store = MemoryStore::default();
    let mut accounts = Accounts::default();
    let account = Account {
        uuid: UUID.into(),
        name: "Notch".into(),
        kind: Kind::Microsoft,
        skin: None,
        cape: None,
    };
    let secrets = Secrets {
        refresh_token: "r".into(),
        minecraft_token: "mc-secret".into(),
        minecraft_expires_at: 1,
        xuid: None,
        owns: true,
        ely_access: None,
        ely_client: None,
    };
    accounts.add(&store, account.clone(), &secrets).unwrap();
    assert_eq!(accounts.selected(), Some(&account));
    assert_eq!(accounts.find("notch"), Some(&account));
    assert_eq!(
        accounts.find("069a79f4-44e9-4726-a5be-fca90e38aaf5"),
        Some(&account)
    );
    let saved = serde_json::to_string(&accounts).unwrap();
    assert!(!saved.contains("mc-secret") && !saved.contains("\"r\""));
    assert!(store.get(UUID).unwrap().unwrap().contains("mc-secret"));
    accounts.remove(&store, UUID).unwrap();
    assert_eq!(
        (accounts.selected(), store.get(UUID).unwrap()),
        (None, None)
    );
    assert!(!store.persistent());
}

/// The OS keychain itself: Credential Manager and the Keychain take one secret per item, and a
/// sign-in's secrets are longer than one item holds. Ignored by default: it writes to the keychain
/// (a test key, removed again).
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
#[ignore = "writes to the OS keychain"]
fn system_keychain_keeps_long_secrets() {
    let key = "test-long-secret";
    let secret = format!("{{\"refresh_token\":\"{}\"}}", "r".repeat(3000));
    SystemStore.set(key, &secret).unwrap();
    assert_eq!(SystemStore.get(key).unwrap(), Some(secret.clone()));
    SystemStore.delete(key).unwrap();
    assert_eq!(SystemStore.get(key).unwrap(), None);
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn long_secrets_split_into_keychain_sized_pieces() {
    // Mixed 1-, 2- and 4-byte characters, so the cuts land inside some of them.
    let secret = "aé🔑".repeat(300);
    let pieces = split_secret(&secret);
    assert!(pieces.len() > 1);
    assert_eq!(pieces.concat(), secret);
    for piece in &pieces {
        assert!(piece.len() <= PIECE);
        assert!(piece.encode_utf16().count() * 2 <= 2560);
    }
    assert_eq!(split_secret("short"), vec!["short"]);
}

#[test]
fn session_files_are_private_and_complete() {
    let dir = std::env::temp_dir().join(format!("horizon-launcher-session-{}", std::process::id()));
    let account = Account {
        uuid: UUID.into(),
        name: "Notch".into(),
        kind: Kind::Microsoft,
        skin: None,
        cape: None,
    };
    let secrets = Secrets {
        refresh_token: "r".into(),
        minecraft_token: "mc-token".into(),
        minecraft_expires_at: 1,
        xuid: Some("25".into()),
        owns: true,
        ely_access: None,
        ely_client: None,
    };
    let path = write_session_file(&dir, &account, &secrets).unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v,
        json!({"name": "Notch", "uuid": UUID, "access_token": "mc-token", "user_type": "msa", "xuid": "25"})
    );
    // The refresh token never leaves the keychain.
    assert!(!v.to_string().contains("\"r\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let other = write_session_file(&dir, &account, &secrets).unwrap();
    assert_ne!(path, other);
    let ely = Account {
        uuid: ELY_UUID.into(),
        name: "ElyPlayer".into(),
        kind: Kind::ElyBy,
        skin: None,
        cape: None,
    };
    let path = write_session_file(
        &dir,
        &ely,
        &Secrets::ely("ely-access".into(), "client".into()),
    )
    .unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        v,
        json!({"name": "ElyPlayer", "uuid": ELY_UUID, "access_token": "ely-access", "user_type": "ely"})
    );
    assert!(!v.to_string().contains("client"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_id_is_configuration() {
    // The run-time variable overrides; empty means not configured.
    std::env::set_var("HORIZON_MSA_CLIENT_ID", " ");
    assert_eq!(client_id(), None);
    std::env::set_var(
        "HORIZON_MSA_CLIENT_ID",
        "00000000-1111-2222-3333-444444444444",
    );
    assert_eq!(
        client_id().as_deref(),
        Some("00000000-1111-2222-3333-444444444444")
    );
    std::env::remove_var("HORIZON_MSA_CLIENT_ID");
}

#[test]
fn offline_names_switch_with_accounts() {
    let store = MemoryStore::default();
    store
        .set("abc", &serde_json::to_string(&secrets("t", true)).unwrap())
        .unwrap();
    let mut a = Accounts {
        accounts: vec![Account {
            uuid: "abc".into(),
            name: "Ludo".into(),
            kind: Kind::Microsoft,
            skin: None,
            cape: None,
        }],
        selected: Some("abc".into()),
        ..Accounts::default()
    };
    assert_eq!(a.player(), Player::Microsoft("abc".into()));
    assert_eq!(a.name_arg(), None);
    a.play_as(&store, Player::Offline("Builder_1".into()))
        .unwrap();
    assert_eq!(a.player(), Player::Offline("Builder_1".into()));
    assert_eq!(a.name_arg(), Some("Builder_1"));
    // Kept once, as first written, whatever the case.
    a.play_as(&store, Player::Offline("builder_1".into()))
        .unwrap();
    assert_eq!(a.offline, ["Builder_1"]);
    assert_eq!(a.name_arg(), Some("Builder_1"));
    assert!(a.add_offline("no spaces").is_err());
    assert!(a.add_offline("ab").is_err());
    assert!(a.add_offline("seventeen_letters").is_err());
    a.play_as(&store, Player::Microsoft("abc".into())).unwrap();
    assert_eq!(a.name_arg(), None, "an account plays with its own name");
    assert!(a.play_as(&store, Player::Microsoft("zzz".into())).is_err());
    a.accounts.push(Account {
        uuid: ELY_UUID.into(),
        name: "ElyPlayer".into(),
        kind: Kind::ElyBy,
        skin: None,
        cape: None,
    });
    a.play_as(&store, Player::ElyBy(ELY_UUID.into())).unwrap();
    assert_eq!(a.player(), Player::ElyBy(ELY_UUID.into()));
    assert_eq!(a.name_arg(), None);
    assert!(a.play_as(&store, Player::ElyBy("zzz".into())).is_err());
    a.play_as(&store, Player::Offline("Builder_1".into()))
        .unwrap();
    // Forgetting drops the look and the name's skin and cape files too.
    let dir = std::env::temp_dir().join(format!("horizon-accounts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (skin, cape) = crate::skins::files(&dir, "builder_1");
    std::fs::write(&skin, b"skin").unwrap();
    std::fs::write(&cape, b"cape").unwrap();
    a.looks.insert(
        "builder_1".into(),
        crate::skins::Look {
            skin: true,
            cape: true,
            ..crate::skins::Look::default()
        },
    );
    a.remove_offline("BUILDER_1", &dir).unwrap();
    assert_eq!(a.player(), Player::GameName);
    assert!(a.looks.is_empty() && !skin.exists() && !cape.exists());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(a.remove_offline("Builder_1", &dir).is_err());
    // An accounts.json from before offline names reads as it was, and writes nothing new.
    let old: Accounts = serde_json::from_str(r#"{"accounts":[],"selected":null}"#).unwrap();
    assert_eq!(old.player(), Player::GameName);
    assert_eq!(
        serde_json::to_string(&old).unwrap(),
        r#"{"accounts":[],"selected":null}"#
    );
}

#[test]
fn the_games_own_name_wears_its_look() {
    let store = MemoryStore::default();
    let dir = std::env::temp_dir().join(format!("horizon-own-look-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let slim = crate::skins::Look {
        model: crate::skins::Model::Slim,
        skin: true,
        cape: true,
    };
    let mut a = Accounts::default();
    a.looks.insert("player12345".into(), slim.clone());
    let (skin, cape) = crate::skins::files(&dir, "Player12345");
    let skin_at = |dir: &Path, name: &str| {
        let (skin, cape) = crate::skins::files(dir, name);
        vec![
            (crate::skins::SKIN_ENV, skin.to_string_lossy().into_owned()),
            (
                crate::skins::MODEL_ENV,
                crate::skins::Model::Slim.name().to_string(),
            ),
            (crate::skins::CAPE_ENV, cape.to_string_lossy().into_owned()),
        ]
    };
    assert!(a.look_env_for(&dir, Some("Player12345")).is_empty());
    std::fs::write(&skin, b"skin").unwrap();
    std::fs::write(&cape, b"cape").unwrap();
    assert_eq!(a.look_env_for(&dir, Some("player12345")), skin_at(&dir, "Player12345"));
    assert!(a.look_env_for(&dir, None).is_empty());
    a.play_as(&store, Player::Offline("Builder_1".into())).unwrap();
    assert!(a.look_env_for(&dir, Some("Player12345")).is_empty());
    a.looks.insert(
        "builder_1".into(),
        crate::skins::Look {
            skin: true,
            ..crate::skins::Look::default()
        },
    );
    let (kept_skin, _) = crate::skins::files(&dir, "Builder_1");
    std::fs::write(&kept_skin, b"skin").unwrap();
    assert_eq!(
        a.look_env_for(&dir, Some("Player12345")),
        [
            (crate::skins::SKIN_ENV, kept_skin.to_string_lossy().into_owned()),
            (crate::skins::MODEL_ENV, "classic".to_string()),
        ]
    );
    a.accounts.push(Account {
        uuid: "abc".into(),
        name: "Ludo".into(),
        kind: Kind::Microsoft,
        skin: None,
        cape: None,
    });
    a.selected = Some("abc".into());
    assert!(a.look_env_for(&dir, Some("Builder_1")).is_empty());
    assert!(a.look_env_for(&dir, Some("Player12345")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_made_up_name_takes_the_look_along() {
    let dir = std::env::temp_dir().join(format!("horizon-move-look-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let slim = crate::skins::Look {
        model: crate::skins::Model::Slim,
        skin: true,
        cape: true,
    };
    let mut a = Accounts::default();
    a.looks.insert("player12345".into(), slim.clone());
    a.looks.insert(
        "builder_1".into(),
        crate::skins::Look {
            skin: true,
            ..crate::skins::Look::default()
        },
    );
    let (old_skin, old_cape) = crate::skins::files(&dir, "Player12345");
    std::fs::write(&old_skin, b"skin").unwrap();
    std::fs::write(&old_cape, b"cape").unwrap();
    assert!(a.move_look(&dir, "Player12345", "Player99999"));
    assert!(!a.looks.contains_key("player12345"));
    assert_eq!(a.looks.get("player99999"), Some(&slim));
    assert_eq!(a.look("Player99999").model, crate::skins::Model::Slim);
    let (skin, cape) = crate::skins::files(&dir, "Player99999");
    assert!(a.look_env_for(&dir, Some("Player99999")).len() == 3);
    assert!(!old_skin.exists() && !old_cape.exists());
    assert_eq!(std::fs::read(&skin).unwrap(), b"skin");
    assert_eq!(std::fs::read(&cape).unwrap(), b"cape");
    assert!(a.looks.contains_key("builder_1"));
    assert!(!a.move_look(&dir, "Player00000", "Player11111"));
    assert!(!a.looks.contains_key("player11111"));
    assert!(a.move_look(&dir, "PLAYER99999", "player99999"));
    assert!(skin.is_file() && a.looks.contains_key("player99999"));
    let _ = std::fs::remove_dir_all(&dir);
}
