//! ely.by accounts: sign-in against authserver.ely.by (the Yggdrasil-style API authlib speaks),
//! renewal, and the profile (skin and cape) from session.ely.by. The tokens live in the keychain
//! beside the Microsoft ones (`Secrets`); accounts.json keeps the name, the UUID and
//! `kind: "elyby"`. No token reaches logs, errors or output.
//!
//! Two-factor accounts: ely.by wants the authenticator code appended to the password as
//! "password:code" on the sign-in request only; renewal needs no code.
use super::*;
use Kind::ElyBy;

/// What sign-in says when ely.by wants the authenticator code (or got a wrong one).
pub const TWO_FACTOR: &str =
    "This ely.by account is protected with two-factor authentication. Enter the current code from your authenticator app.";
const NO_PROFILE: &str =
    "This ely.by account has no Minecraft profile yet. Create one on ely.by (or pick a username there), then sign in again.";
/// What Play says when ely.by no longer accepts the stored session.
pub const EXPIRED: &str = "Your ely.by sign-in expired. Sign in again.";

/// A new random client token: 32 hex characters.
fn client_token() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What an authenticate or refresh answer holds: the profile (UUID, name), the access token and
/// the client token. None: the answer carried no profile (the account never chose a Minecraft
/// username on ely.by).
fn read_answer(v: &Value, sent_client: &str) -> Result<Option<(String, String, String, String)>, String> {
    let access = str_field(v, "accessToken").unwrap_or_default();
    if access.is_empty() {
        return Err("authserver.ely.by's answer had no access token.".into());
    }
    let Some(p) = v.get("selectedProfile").filter(|p| p.is_object()) else {
        return Ok(None);
    };
    let uuid = str_field(p, "id").unwrap_or_default().replace('-', "").to_lowercase();
    let name = str_field(p, "name").unwrap_or_default();
    if uuid.is_empty() || name.is_empty() {
        return Ok(None);
    }
    let client = str_field(v, "clientToken")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| sent_client.to_owned());
    Ok(Some((uuid, name, access, client)))
}

/// ely.by's answer to a refused sign-in: the two-factor ask, a wrong code, a wrong login, an
/// account not activated yet, or what ely.by said.
fn refusal(status: u16, v: &Value, code: &str) -> String {
    let said = |v: &Value| str_field(v, "errorMessage").unwrap_or_default();
    let detail = said(v);
    let lower = detail.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if status == 401 || status == 403 {
        if says(&["two factor", "two-factor", "2fa", "totp"]) {
            return TWO_FACTOR.into();
        }
        if !code.is_empty() {
            return "The two-factor code was not accepted. Check the code in your authenticator app and try again.".into();
        }
        if says(&["invalid credentials"]) {
            return "Wrong ely.by login or password.".into();
        }
        let cut: String = detail.chars().take(300).collect();
        if says(&["not activated", "activate", "confirm", "e-mail", "email"]) {
            return if detail.is_empty() {
                "This ely.by account has not been activated yet. Check the e-mail ely.by sent you.".into()
            } else {
                cut
            };
        }
        return if detail.is_empty() {
            "ely.by did not accept the sign-in.".into()
        } else {
            format!("ely.by did not accept the sign-in: {cut}")
        };
    }
    if status >= 500 {
        return format!("authserver.ely.by had a problem ({status}). Try again in a moment.");
    }
    let cut: String = detail.chars().take(200).collect();
    if detail.is_empty() {
        format!("ely.by did not accept the sign-in ({status}).")
    } else {
        format!("ely.by did not accept the sign-in: {cut}")
    }
}

/// Signs in to ely.by (login: e-mail or username; code: the authenticator code, empty when the
/// account has no two-factor) and returns the account, with its skin and cape when the session
/// server answers, and its secrets.
pub fn authenticate(ep: &Endpoints, login: &str, password: &str, code: &str) -> Result<(Account, Secrets), String> {
    let user = login.trim();
    let code = code.trim();
    if user.is_empty() {
        return Err("Enter your ely.by login (your e-mail or username) and password.".into());
    }
    if password.is_empty() {
        return Err("Enter your ely.by password.".into());
    }
    let client = client_token();
    let body = json!({
        "username": user,
        "password": if code.is_empty() { password.to_owned() } else { format!("{password}:{code}") },
        "clientToken": client,
        "requestUser": false,
    });
    let (status, v) = send(
        request_to("POST", &format!("{}/authenticate", ep.ely_auth)),
        Some(Body::Json(body)),
        "authserver.ely.by",
    )?;
    if status != 200 {
        return Err(refusal(status, &v, code));
    }
    let Some((uuid, name, access, client)) = read_answer(&v, &client)? else {
        return Err(NO_PROFILE.into());
    };
    let (skin, cape) = look(ep, &uuid).unwrap_or((None, None));
    Ok((
        Account {
            uuid,
            name,
            kind: ElyBy,
            skin,
            cape,
        },
        Secrets::ely(access, client),
    ))
}

/// Why renewing an ely.by session failed.
pub enum Refused {
    /// ely.by no longer accepts the token: sign in again.
    Expired,
    /// No answer, or a problem on ely.by's side: the last session stands.
    Unavailable(String),
}

/// Renews an ely.by session: the account as ely.by has it now (name, skin, cape) and the
/// renewed secrets. `account` must be the ely.by account the secrets belong to.
pub fn refresh(ep: &Endpoints, account: &Account, secrets: &Secrets) -> Result<(Account, Secrets), Refused> {
    let (Some(access), Some(client)) = (secrets.ely_access.as_deref(), secrets.ely_client.as_deref()) else {
        return Err(Refused::Expired);
    };
    let body = json!({ "accessToken": access, "clientToken": client, "requestUser": false });
    let (status, v) = send(
        request_to("POST", &format!("{}/refresh", ep.ely_auth)),
        Some(Body::Json(body)),
        "authserver.ely.by",
    )
    .map_err(Refused::Unavailable)?;
    let error = str_field(&v, "error").unwrap_or_default();
    if status == 401 || status == 403 || error == "ForbiddenOperationException" {
        return Err(Refused::Expired);
    }
    if status != 200 {
        return Err(Refused::Unavailable(if status >= 500 {
            format!("authserver.ely.by had a problem ({status}).")
        } else {
            format!("authserver.ely.by refused to renew the sign-in ({status}).")
        }));
    }
    let Some((uuid, name, access, client)) = read_answer(&v, client).map_err(Refused::Unavailable)? else {
        return Err(Refused::Expired);
    };
    if uuid != account.uuid {
        return Err(Refused::Expired);
    }
    let (skin, cape) = look(ep, &uuid).unwrap_or_else(|| (account.skin.clone(), account.cape.clone()));
    Ok((
        Account {
            uuid,
            name,
            kind: ElyBy,
            skin,
            cape,
        },
        Secrets::ely(access, client),
    ))
}

/// A look as session.ely.by describes it: the skin (texture URL and model) and the cape URL.
type Look = (Option<(String, String)>, Option<String>);

/// The profile from session.ely.by: its skin (URL and model) and its cape. None when the session
/// server didn't answer properly, so the look kept before stays.
pub fn look(ep: &Endpoints, uuid: &str) -> Option<Look> {
    if uuid.is_empty() {
        return None;
    }
    let (status, v) = send(
        request_to("GET", &format!("{}/profile/{uuid}", ep.ely_session)),
        None,
        "session.ely.by",
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    profile_look(&v)
}

/// The textures inside a session server profile: properties["textures"].value is base64 JSON
/// holding textures.SKIN (url, metadata.model) and textures.CAPE (url).
fn profile_look(v: &Value) -> Option<Look> {
    let properties = v.get("properties")?.as_array()?;
    let value = properties
        .iter()
        .find(|p| str_field(p, "name").as_deref() == Some("textures"))
        .and_then(|p| str_field(p, "value"))?;
    let decoded = base64_decode(&value)?;
    let json: Value = serde_json::from_slice(&decoded).ok()?;
    let textures = json.get("textures")?;
    let url = |key: &str| {
        textures
            .get(key)
            .and_then(|t| str_field(t, "url"))
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    };
    let skin = url("SKIN").map(|u| {
        let slim = textures
            .pointer("/SKIN/metadata/model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("slim"));
        (u, if slim { "slim".to_owned() } else { "classic".to_owned() })
    });
    Some((skin, url("CAPE")))
}

/// Base64 (standard or URL-safe alphabet, padded or not) to bytes; None when it isn't base64.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u8> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        })
    };
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        let v = value(c)? as u32;
        buffer = (buffer << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}
