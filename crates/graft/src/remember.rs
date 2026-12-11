//! The remember-me cookie, translated between Laravel Classic's format,
//! `id|remember_token|signature` in the `remember_web_<sha1>` cookie, and
//! Laravel for Rust's JSON `remember_web` cookie, so a user remembered by either
//! app stays logged in on both.
//!
//! Both frameworks encrypt cookie values the same way, prefixed with an HMAC of
//! the cookie's name. Laravel for Rust attaches the cookies it sets outside
//! every middleware that `EncryptCookies` wraps, so this middleware runs just
//! outside `EncryptCookies` and works on encrypted values.

use hmac::{Hmac, Mac};
use laravel::crypt::Encrypter;
use laravel::http::{HeaderValue, Next, Request, Response, header, middleware};
use serde_json::{Value, json};
use sha1::Sha1;

use crate::keys::{self, Keys};

const RUST_COOKIE: &str = "remember_web";

/// Prepend it to the `web` middleware group, so it runs outside `EncryptCookies`:
/// `middleware.web(|web| { web.prepend(rust_classic::remember::remember_cookie); })`.
#[middleware]
pub async fn remember_cookie(request: Request, next: Next) -> laravel::Result<Response> {
    let encrypter = request.encrypter()?.clone();
    let keys = Keys::from_config()?;
    let classic_cookie = format!("remember_web_{}", keys::guard_hash());

    let mut http = request.into_http();
    let sent = cookies(http.headers())
        .find(|(name, _)| *name == classic_cookie)
        .map(|(_, value)| value);
    if let Some(sent) = sent
        && let Some(value) = to_rust(&sent, &classic_cookie, &encrypter, &keys).await?
    {
        let others: Vec<String> = cookies(http.headers())
            .filter(|(name, _)| *name != RUST_COOKIE)
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let header = [others, vec![format!("{RUST_COOKIE}={value}")]].concat().join("; ");
        http.headers_mut().insert(
            header::COOKIE,
            HeaderValue::try_from(header).map_err(|e| laravel::Error::msg(e.to_string()))?,
        );
    }

    let mut response = next.run(Request::from_http(http)).await;

    let set: Vec<HeaderValue> = response.headers().get_all(header::SET_COOKIE).iter().cloned().collect();
    response.headers_mut().remove(header::SET_COOKIE);
    for value in set {
        let translated = match value.to_str().ok().and_then(|v| v.strip_prefix("remember_web=")) {
            Some(rest) => {
                let (cookie_value, attributes) = rest.split_once(';').map_or((rest, ""), |(v, a)| (v, a));
                let classic = to_classic(cookie_value, &classic_cookie, &encrypter, &keys)
                    .await?
                    .unwrap_or_default();
                let separator = if attributes.is_empty() { "" } else { ";" };
                HeaderValue::try_from(format!("{classic_cookie}={classic}{separator}{attributes}"))
                    .map_err(|e| laravel::Error::msg(e.to_string()))?
            }
            None => value,
        };
        response.headers_mut().append(header::SET_COOKIE, translated);
    }
    Ok(response)
}

/// Laravel Classic's cookie value as Laravel for Rust's, both encrypted.
async fn to_rust(value: &str, name: &str, encrypter: &Encrypter, keys: &Keys) -> laravel::Result<Option<String>> {
    let Some(plain) = decrypt(value, name, encrypter) else {
        return Ok(None);
    };
    // Recaller::valid(): "id|token|hash", with an ID and a token.
    let mut segments = plain.splitn(3, '|');
    let (Some(id), Some(token), Some(hash)) = (segments.next(), segments.next(), segments.next()) else {
        return Ok(None);
    };
    let Ok(id) = id.trim().parse::<i64>() else {
        return Ok(None);
    };
    if token.trim().is_empty() {
        return Ok(None);
    }
    let Some(password) = keys::password_of(id).await? else {
        return Ok(None);
    };
    let Some(fingerprint) = keys.to_rust(&password, hash) else {
        return Ok(None);
    };
    let json = json!({ "id": id, "token": token, "fingerprint": fingerprint }).to_string();
    encrypt(&json, RUST_COOKIE, encrypter).map(Some)
}

/// Laravel for Rust's cookie value as Laravel Classic's, both encrypted. Returns
/// `None` for a value that isn't a remembered user, such as a removal's.
async fn to_classic(value: &str, name: &str, encrypter: &Encrypter, keys: &Keys) -> laravel::Result<Option<String>> {
    let Some(plain) = decrypt(value, RUST_COOKIE, encrypter) else {
        return Ok(None);
    };
    let Ok(remembered) = serde_json::from_str::<Value>(&plain) else {
        return Ok(None);
    };
    let Some(id) = remembered.get("id").and_then(keys::user_id) else {
        return Ok(None);
    };
    let token = remembered.get("token").and_then(Value::as_str).unwrap_or_default();
    let fingerprint = remembered
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(password) = keys::password_of(id).await? else {
        return Ok(None);
    };
    let signature = keys.to_classic(&password, fingerprint).unwrap_or_default();
    encrypt(&format!("{id}|{token}|{signature}"), name, encrypter).map(Some)
}

/// The cookies a request sent, as name and (still encrypted) value.
fn cookies(headers: &header::HeaderMap) -> impl Iterator<Item = (String, String)> + '_ {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
}

/// Laravel's cookie value prefix: `hash_hmac('sha1', $name.'v2', $key).'|'`.
fn prefix(name: &str, key: &[u8]) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(name.as_bytes());
    mac.update(b"v2");
    format!("{}|", hex::encode(mac.finalize().into_bytes()))
}

fn decrypt(value: &str, name: &str, encrypter: &Encrypter) -> Option<String> {
    // PHP's setcookie() percent-encodes the value.
    let value = percent_decode(value);
    let plain = encrypter.decrypt_string(&value).ok()?;
    encrypter
        .keys()
        .find_map(|key| plain.strip_prefix(prefix(name, key).as_str()).map(str::to_owned))
}

fn encrypt(value: &str, name: &str, encrypter: &Encrypter) -> laravel::Result<String> {
    encrypter
        .encrypt_string(&format!("{}{value}", prefix(name, encrypter.key())))
        .map_err(|e| laravel::Error::msg(e.to_string()))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = value.get(i + 1..i + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
