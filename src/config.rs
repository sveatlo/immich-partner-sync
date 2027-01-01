use std::fs::{self, File};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use reqwest::Url;
use reqwest::header::HeaderValue;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    server_url: String,
    #[serde(default)]
    allow_in_cluster_http: bool,
    journal_path: Option<PathBuf>,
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
    pub a: Account,
    pub b: Account,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let bytes = read_file(path, 16 * 1024).ok_or("cannot read config file within limit")?;
        let Settings {
            server_url,
            allow_in_cluster_http,
            journal_path,
            account_a,
            account_b,
        } = serde_json::from_slice(&bytes).map_err(|_| "invalid config JSON")?;
        let origin =
            server_origin(&server_url, allow_in_cluster_http).ok_or("invalid server origin")?;
        if account_a.user_id == account_b.user_id
            || account_a.send_album_id == account_b.send_album_id
            || account_a.api_key_file == account_b.api_key_file
        {
            return Err("accounts must have distinct user IDs, albums, and key files");
        }
        Ok(Self {
            origin,
            journal_path,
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

fn server_origin(raw: &str, allow_in_cluster_http: bool) -> Option<Url> {
    let mut url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
    {
        return None;
    }
    match url.scheme() {
        "https" => Some(url),
        "http" => {
            if host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
            {
                return Some(url);
            }
            if !allow_in_cluster_http {
                return None;
            }
            let name = host.strip_suffix('.').unwrap_or(host);
            let (service, namespace) = name.strip_suffix(".svc.cluster.local")?.split_once('.')?;
            if !valid_dns_label(service) || !valid_dns_label(namespace) {
                return None;
            }
            // An absolute name prevents the pod resolver from trying search suffixes first.
            url.set_host(Some(&format!("{name}."))).ok()?;
            Some(url)
        }
        _ => None,
    }
}

fn valid_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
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
    fn cluster_http_uses_an_absolute_dns_name_and_preserves_the_port() {
        let expected = "http://photo-api.media.svc.cluster.local.:2283/";
        for url in ["http://photo-api.media.svc.cluster.local:2283", expected] {
            assert_eq!(server_origin(url, true).unwrap().as_str(), expected);
        }
        for url in ["http://[::1]:2283/", "https://photos.example.com/"] {
            assert_eq!(server_origin(url, true), server_origin(url, false));
            assert_eq!(server_origin(url, true).unwrap().as_str(), url);
        }
    }

    #[test]
    fn cluster_http_rejects_non_service_hosts_and_non_origins() {
        for url in [
            "http://photos.example.com",
            "http://192.0.2.1:2283",
            "http://photo-api.media.svc:2283",
            "http://media.svc.cluster.local",
            "http://extra.photo-api.media.svc.cluster.local",
            "http://photo-api.media.svc.cluster.local.example.com",
            "http://photo-api.media.not-svc.cluster.local",
            "http://photo-api..svc.cluster.local",
            "http://-photo.media.svc.cluster.local",
            "http://photo.media-.svc.cluster.local",
            "http://photo_api.media.svc.cluster.local",
            "http://user@photo.media.svc.cluster.local",
            "http://photo.media.svc.cluster.local:0",
            "http://photo.media.svc.cluster.local/api",
            "http://photo.media.svc.cluster.local?query",
            "http://photo.media.svc.cluster.local#fragment",
            &format!("http://{}.media.svc.cluster.local", "a".repeat(64)),
        ] {
            assert!(server_origin(url, true).is_none(), "{url}");
        }
    }
}
