//! Microsoft device code login -> Xbox Live -> XSTS -> Minecraft Services.

use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const DEVICE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";

/// A signed-in player. Held in memory only, never written to disk.
#[derive(Clone)]
pub struct Session {
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    pub expires_at: Instant,
}

pub fn login(
    http: &Client,
    client_id: &str,
    cancel: &AtomicBool,
    on_code: impl Fn(String, String),
    on_status: impl Fn(&str),
) -> Result<Session, String> {
    let ms_token = microsoft_token(http, client_id, cancel, on_code)?;

    on_status("Signing in to Xbox Live...");
    let xbl = post_json(
        http,
        "https://user.auth.xboxlive.com/user/authenticate",
        &json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("d={ms_token}")
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        }),
        "Xbox Live",
    )?;
    let xbl_token = text(&xbl, "/Token")?;

    on_status("Authorizing with XSTS...");
    let response = http
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header("Accept", "application/json")
        .json(&json!({
            "Properties": { "SandboxId": "RETAIL", "UserTokens": [xbl_token] },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .map_err(|e| format!("XSTS: {e}"))?;
    if response.status().as_u16() == 401 {
        let body: Value = response.json().unwrap_or_default();
        return Err(xsts_error(body["XErr"].as_u64().unwrap_or(0)));
    }
    let xsts = read_json(response, "XSTS")?;
    let xsts_token = text(&xsts, "/Token")?;
    let user_hash = text(&xsts, "/DisplayClaims/xui/0/uhs")?;

    on_status("Signing in to Minecraft...");
    let response = http
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&json!({ "identityToken": format!("XBL3.0 x={user_hash};{xsts_token}") }))
        .send()
        .map_err(|e| format!("Minecraft login: {e}"))?;
    if response.status().as_u16() == 403 {
        return Err(
            "Minecraft refused this app (HTTP 403). Your Azure client ID must be \
                    approved first: https://aka.ms/mce-reviewappid"
                .into(),
        );
    }
    let mc = read_json(response, "Minecraft login")?;
    let access_token = text(&mc, "/access_token")?;
    let lifetime = mc["expires_in"].as_u64().unwrap_or(86_400);

    on_status("Loading your profile...");
    let response = http
        .get("https://api.minecraftservices.com/minecraft/profile")
        .bearer_auth(&access_token)
        .send()
        .map_err(|e| format!("Profile: {e}"))?;
    if response.status().as_u16() == 404 {
        return Err(
            "This account has no Minecraft: Java Edition profile. Check that it owns \
                    the game and has chosen a username."
                .into(),
        );
    }
    let profile = read_json(response, "Profile")?;

    Ok(Session {
        username: text(&profile, "/name")?,
        uuid: text(&profile, "/id")?,
        access_token,
        expires_at: Instant::now() + Duration::from_secs(lifetime),
    })
}

fn microsoft_token(
    http: &Client,
    client_id: &str,
    cancel: &AtomicBool,
    on_code: impl Fn(String, String),
) -> Result<String, String> {
    let response = http
        .post(DEVICE_URL)
        .form(&[("client_id", client_id), ("scope", "XboxLive.signin")])
        .send()
        .map_err(|e| format!("Microsoft: {e}"))?;
    let device = read_json(response, "Microsoft device code")?;
    let device_code = text(&device, "/device_code")?;
    on_code(
        text(&device, "/user_code")?,
        text(&device, "/verification_uri")?,
    );

    let mut interval = device["interval"].as_u64().unwrap_or(5);
    let deadline =
        Instant::now() + Duration::from_secs(device["expires_in"].as_u64().unwrap_or(900));

    while Instant::now() < deadline {
        // Sleep in short steps so Cancel responds quickly.
        for _ in 0..interval * 10 {
            if cancel.load(Ordering::Relaxed) {
                return Err("Sign-in cancelled".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let body: Value = http
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id),
                ("device_code", device_code.as_str()),
            ])
            .send()
            .and_then(Response::json)
            .map_err(|e| format!("Microsoft token: {e}"))?;

        if let Some(token) = body["access_token"].as_str() {
            return Ok(token.to_owned());
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            _ => {
                let why = body["error_description"]
                    .as_str()
                    .or(body["error"].as_str())
                    .unwrap_or("unknown error");
                return Err(format!("Microsoft sign-in failed: {why}"));
            }
        }
    }
    Err("The sign-in code expired. Try again.".into())
}

fn post_json(http: &Client, url: &str, body: &Value, what: &str) -> Result<Value, String> {
    let response = http
        .post(url)
        .header("Accept", "application/json")
        .json(body)
        .send()
        .map_err(|e| format!("{what}: {e}"))?;
    read_json(response, what)
}

fn read_json(response: Response, what: &str) -> Result<Value, String> {
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        let short: String = body.chars().take(300).collect();
        return Err(format!("{what} failed ({status}): {short}"));
    }
    response
        .json()
        .map_err(|e| format!("{what}: bad JSON: {e}"))
}

fn text(value: &Value, pointer: &str) -> Result<String, String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("Server response is missing {pointer}"))
}

fn xsts_error(code: u64) -> String {
    match code {
        2148916227 => "This account is banned from Xbox.".into(),
        2148916233 => "This Microsoft account has no Xbox profile. Create one at xbox.com.".into(),
        2148916235 => "Xbox Live is not available in this account's country.".into(),
        2148916236 => "This account needs adult verification on xbox.com.".into(),
        2148916238 => "This is a child account. An adult must add it to a Microsoft family.".into(),
        other => format!("XSTS refused the login (XErr {other})."),
    }
}
