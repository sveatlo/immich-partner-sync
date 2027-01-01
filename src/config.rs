use std::fs::{self, File};
use std::io::Read;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use reqwest::Url;
use reqwest::header::HeaderValue;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    server_url: String,
    #[serde(default)]
    allow_http: bool,
    journal_path: Option<PathBuf>,
    apply_budget_seconds: Option<NonZeroU32>,
    account_a: AccountSettings,
    account_b: AccountSettings,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountSettings {
    user_id: String,
    send_album_id: String,
    api_key_file: PathBuf,
}

pub struct Account {
    pub user_id: String,
    pub send_album_id: String,
    pub key: HeaderValue,
}

pub struct Config {
    pub origin: Url,
    pub journal_path: Option<PathBuf>,
    pub apply_budget_seconds: Option<NonZeroU32>,
    pub a: Account,
    pub b: Account,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let bytes = read_file(path, 16 * 1024).ok_or("cannot read config file within limit")?;
        let Settings {
            server_url,
            allow_http,
            journal_path,
            apply_budget_seconds,
            account_a,
            account_b,
        } = serde_json::from_slice(&bytes).map_err(|_| "invalid config JSON")?;
        let origin = server_origin(&server_url, allow_http).ok_or("invalid server origin")?;
        if account_a.user_id == account_b.user_id
            || account_a.send_album_id == account_b.send_album_id
            || account_a.api_key_file == account_b.api_key_file
        {
            return Err("accounts must have distinct user IDs, albums, and key files");
        }
        Ok(Self {
            origin,
            journal_path,
            apply_budget_seconds,
            a: account_a
                .load()
                .map_err(|()| "invalid account A IDs or key file")?,
            b: account_b
                .load()
                .map_err(|()| "invalid account B IDs or key file")?,
        })
    }
}

impl AccountSettings {
    fn load(self) -> Result<Account, ()> {
        if !valid_id(&self.user_id)
            || !valid_id(&self.send_album_id)
            || !self.api_key_file.is_absolute()
        {
            return Err(());
        }
        let bytes = read_file(&self.api_key_file, 4096).ok_or(())?;
        let token = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(&bytes);
        if token.is_empty() || !token.iter().all(u8::is_ascii_graphic) {
            return Err(());
        }
        let mut key = HeaderValue::from_bytes(token).map_err(|_| ())?;
        key.set_sensitive(true);
        Ok(Account {
            user_id: self.user_id,
            send_album_id: self.send_album_id,
            key,
        })
    }
}

pub fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 36
        && b[14] == b'4'
        && matches!(b[19], b'8' | b'9' | b'a' | b'b')
        && b.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
        })
}

fn server_origin(raw: &str, allow_http: bool) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let scheme_allowed = url.scheme() == "https"
        || (url.scheme() == "http"
            && (allow_http
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())));
    (scheme_allowed
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0))
    .then_some(url)
}

fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::server_origin;

    #[test]
    fn http_opt_in_preserves_the_configured_origin() {
        for url in [
            "http://photos.example.com/",
            "http://immich:2283/",
            "http://192.0.2.1:2283/",
            "http://[2001:db8::1]:2283/",
            "http://photo-api.media.svc.cluster.local.:2283/",
        ] {
            assert!(server_origin(url, false).is_none(), "{url}");
            assert_eq!(server_origin(url, true).unwrap().as_str(), url);
        }
        for url in ["http://[::1]:2283/", "https://photos.example.com/"] {
            assert_eq!(server_origin(url, true), server_origin(url, false));
            assert_eq!(server_origin(url, true).unwrap().as_str(), url);
        }
    }

    #[test]
    fn http_opt_in_still_requires_an_http_or_https_origin() {
        for url in [
            "ftp://photos.example.com",
            "http://user:pass@photos.example.com",
            "http://photos.example.com:0",
            "http://photos.example.com/api",
            "http://photos.example.com?query",
            "http://photos.example.com#fragment",
        ] {
            assert!(server_origin(url, true).is_none(), "{url}");
        }
    }
}
