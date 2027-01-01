use std::io::Read;
use std::thread;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use reqwest::blocking::{Client, RequestBuilder, Response, multipart};
use reqwest::header::HeaderValue;
use reqwest::{StatusCode, Url, redirect, retry};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
use crate::config::valid_id;
use crate::media::PreparedMedia;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RESPONSE: u64 = 1024 * 1024;

pub struct Immich {
    client: Client,
    origin: Url,
}

#[derive(Deserialize)]
pub struct User {
    pub id: String,
}

#[derive(Deserialize)]
struct ServerVersion {
    major: u32,
    minor: u32,
    patch: u32,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    prerelease: Option<u32>,
}

#[derive(Deserialize)]
struct AlbumId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    pub id: String,
    pub album_name: String,
    pub shared: bool,
    pub has_shared_link: bool,
    pub album_users: Vec<AlbumUser>,
    pub asset_count: usize,
    pub album_thumbnail_asset_id: Option<String>,
    pub updated_at: String,
    pub last_modified_asset_timestamp: Option<String>,
}

#[derive(Deserialize)]
pub struct AlbumUser {
    pub role: String,
    pub user: User,
}

#[derive(Deserialize)]
struct SearchResult {
    assets: Page,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub count: usize,
    pub items: Vec<Asset>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub next_cursor: Option<String>,
    pub next_page: Option<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub id: String,
    pub owner_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub visibility: String,
    pub is_trashed: bool,
    pub is_offline: bool,
    pub is_edited: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub live_photo_video_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetDetails {
    #[serde(flatten)]
    pub asset: Asset,
    pub checksum: String,
    pub file_created_at: DateTime<Utc>,
    pub local_date_time: DateTime<Utc>,
    exif_info: Option<ExifInfo>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    stack: Option<AssetStack>,
}

impl AssetDetails {
    pub fn has_exif_row(&self) -> bool {
        self.exif_info.is_some()
    }

    pub fn extracted_at(&self) -> Option<DateTime<Utc>> {
        self.exif_info.as_ref()?.date_time_original
    }

    pub fn location(&self) -> Option<Location> {
        let exif = self.exif_info.as_ref()?;
        Location::new(exif.latitude?, exif.longitude?)
    }

    pub fn local_day(&self) -> NaiveDate {
        self.local_date_time.date_naive()
    }

    pub fn is_stacked(&self) -> bool {
        self.stack.is_some()
    }

    pub fn is_non_primary_stack_member(&self) -> bool {
        self.stack
            .as_ref()
            .is_some_and(|stack| stack.primary_asset_id != self.asset.id)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetStack {
    primary_asset_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExifInfo {
    date_time_original: Option<DateTime<Utc>>,
    latitude: Option<f64>,
    longitude: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct Location {
    latitude: f64,
    longitude: f64,
}

impl Location {
    pub fn new(latitude: f64, longitude: f64) -> Option<Self> {
        ((-90.0..=90.0).contains(&latitude) && (-180.0..=180.0).contains(&longitude)).then_some(
            Self {
                latitude,
                longitude,
            },
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edits {
    asset_id: String,
    edits: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct UploadCheck {
    results: Vec<CheckResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckResult {
    id: String,
    action: String,
    reason: Option<String>,
    asset_id: Option<String>,
    is_trashed: Option<bool>,
}

pub enum Duplicate {
    Absent,
    Found(String),
    Trashed(String),
}

impl Duplicate {
    pub fn match_id(&self) -> Option<&str> {
        match self {
            Self::Found(id) | Self::Trashed(id) => Some(id),
            Self::Absent => None,
        }
    }
}

#[derive(Deserialize)]
struct UploadResponse {
    id: String,
    status: String,
}

pub struct Upload {
    pub id: String,
    pub duplicate: bool,
}

pub enum UploadKind<'a> {
    Timeline,
    HiddenMotion,
    LiveStill(&'a str),
}

#[derive(Deserialize)]
struct CleanupResult {
    id: String,
    success: bool,
    error: Option<String>,
}

pub enum Cleanup {
    Removed,
    Absent,
    Denied,
}

impl Immich {
    pub fn new(origin: Url) -> Result<Self, &'static str> {
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| "cannot initialize HTTP client")?;
        Ok(Self { client, origin })
    }

    pub fn is_v4_0_1(&self) -> Result<bool, String> {
        let version: ServerVersion =
            self.read_json(|| self.client.get(self.url("server/version")))?;
        Ok(matches!(
            version,
            ServerVersion {
                major: 4,
                minor: 0,
                patch: 1,
                prerelease: None
            }
        ))
    }

    pub fn who_am_i(&self, key: &HeaderValue) -> Result<User, String> {
        self.get(key, "users/me")
    }

    pub fn album(&self, key: &HeaderValue, id: &str) -> Result<Album, String> {
        self.get(key, &format!("albums/{id}"))
    }

    pub fn selection_present(
        &self,
        key: &HeaderValue,
        album: &str,
        id: &str,
    ) -> Result<bool, String> {
        let mut url = self.url("albums");
        url.query_pairs_mut().append_pair("assetId", id);
        let albums: Vec<AlbumId> =
            self.read_json(|| self.client.get(url.clone()).header("x-api-key", key))?;
        let mut seen = std::collections::BTreeSet::new();
        for entry in &albums {
            if !valid_id(&entry.id) || !seen.insert(entry.id.as_str()) {
                return Err("invalid album membership response".into());
            }
        }
        Ok(seen.contains(album))
    }

    pub fn album_page(
        &self,
        key: &HeaderValue,
        album: &str,
        size: usize,
        cursor: Option<&str>,
    ) -> Result<Page, String> {
        let mut body = album_search(album, size);
        if let Some(cursor) = cursor {
            body["cursor"] = json!(cursor);
        }
        self.search(key, &body)
    }

    pub fn album_item(&self, key: &HeaderValue, album: &str, id: &str) -> Result<Page, String> {
        let mut body = album_search(album, 1);
        body["filter"]["id"] = json!({"eq":id});
        self.search(key, &body)
    }

    fn search(&self, key: &HeaderValue, body: &serde_json::Value) -> Result<Page, String> {
        let result: SearchResult = self.read_json(|| {
            self.client
                .post(self.url("search/metadata"))
                .header("x-api-key", key)
                .json(body)
        })?;
        Ok(result.assets)
    }

    pub fn asset(&self, key: &HeaderValue, id: &str) -> Result<AssetDetails, String> {
        self.get(key, &format!("assets/{id}"))
    }

    pub fn edits(&self, key: &HeaderValue, id: &str) -> Result<Vec<serde_json::Value>, String> {
        let response: Edits = self.get(key, &format!("assets/{id}/edits"))?;
        if response.asset_id != id {
            return Err("unexpected asset in edit response".into());
        }
        Ok(response.edits)
    }

    pub fn original(&self, key: &HeaderValue, id: &str) -> Result<Response, String> {
        let mut url = self.url(&format!("assets/{id}/original"));
        url.set_query(Some("edited=false"));
        let request = self
            .client
            .get(url)
            .header("x-api-key", key)
            .timeout(MEDIA_TIMEOUT);
        send(request, StatusCode::OK)
    }

    pub fn check_duplicate(
        &self,
        key: &HeaderValue,
        id: &str,
        checksum: &str,
    ) -> Result<Duplicate, String> {
        let [result] = self.check_duplicates(key, [(id, checksum)])?;
        Ok(result)
    }

    pub fn check_duplicates<const N: usize>(
        &self,
        key: &HeaderValue,
        checks: [(&str, &str); N],
    ) -> Result<[Duplicate; N], String> {
        let invalid = "unexpected duplicate check result";
        let assets = checks.map(|(id, checksum)| json!({"id":id,"checksum":checksum}));
        let body = json!({"assets":assets.as_slice()});
        let mut response: UploadCheck = self.read_json(|| {
            self.client
                .post(self.url("assets/bulk-upload-check"))
                .header("x-api-key", key)
                .json(&body)
        })?;
        if response.results.len() != N {
            return Err(invalid.into());
        }
        let mut duplicates = Vec::with_capacity(N);
        for (id, _) in checks {
            let index = response
                .results
                .iter()
                .position(|result| result.id == id)
                .ok_or(invalid)?;
            let result = response.results.swap_remove(index);
            let duplicate = match (
                result.action.as_str(),
                result.reason.as_deref(),
                result.asset_id,
                result.is_trashed,
            ) {
                ("accept", None, None, None) => Duplicate::Absent,
                ("reject", Some("duplicate"), Some(id), Some(trashed)) if valid_id(&id) => {
                    if trashed {
                        Duplicate::Trashed(id)
                    } else {
                        Duplicate::Found(id)
                    }
                }
                _ => return Err(invalid.into()),
            };
            duplicates.push(duplicate);
        }
        duplicates.try_into().map_err(|_| invalid.into())
    }

    pub fn playback(&self, key: &HeaderValue, id: &str) -> Result<Response, String> {
        send(
            self.client
                .get(self.url(&format!("assets/{id}/video/playback")))
                .header("x-api-key", key)
                .timeout(MEDIA_TIMEOUT),
            StatusCode::OK,
        )
    }

    pub fn upload(
        &self,
        key: &HeaderValue,
        media: &PreparedMedia,
        capture: DateTime<Utc>,
        kind: UploadKind<'_>,
    ) -> Result<Upload, String> {
        let bytes = multipart::Part::reader_with_length(media.open()?, media.len())
            .file_name(media.filename())
            .mime_str(media.mime())
            .map_err(|_| "invalid upload MIME type")?;
        let capture = capture.to_rfc3339_opts(SecondsFormat::Millis, true);
        // If there is no embedded date, Immich uses the earliest file timestamp.
        let form = multipart::Form::new()
            .text("fileCreatedAt", capture.clone())
            .text("fileModifiedAt", capture)
            .text(
                "visibility",
                if matches!(kind, UploadKind::HiddenMotion) {
                    "hidden"
                } else {
                    "timeline"
                },
            )
            .part("assetData", bytes);
        let form = match kind {
            UploadKind::LiveStill(id) => form.text("livePhotoVideoId", id.to_owned()),
            _ => form,
        };
        let request = self
            .client
            .post(self.url("assets"))
            .header("x-api-key", key)
            .header("x-immich-checksum", media.checksum())
            .multipart(form)
            .timeout(MEDIA_TIMEOUT);
        let response = request.send().map_err(|_| "HTTP request failed")?;
        let status = response.status();
        if !matches!(status, StatusCode::CREATED | StatusCode::OK) {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let response: UploadResponse = decode_json(response)?;
        if !matches!(
            (status, response.status.as_str()),
            (StatusCode::CREATED, "created") | (StatusCode::OK, "duplicate")
        ) || !valid_id(&response.id)
        {
            return Err("upload response did not identify a destination".into());
        }
        Ok(Upload {
            id: response.id,
            duplicate: status == StatusCode::OK,
        })
    }

    pub fn on_timeline(&self, key: &HeaderValue, copy: &Asset) -> Result<bool, String> {
        // Turning off stacks in metadata search would also exclude their primary assets.
        let page = self.search(
            key,
            &json!({"size":1,"withStacked":true,"filter":{
                "id":{"eq":copy.id},"visibility":{"eq":"timeline"},"trashedAt":{"eq":null}
            }}),
        )?;
        Ok(page.count == 1
            && page.next_cursor.is_none()
            && page.next_page.is_none()
            && page.items.as_slice() == std::slice::from_ref(copy))
    }

    pub fn remove_selection(
        &self,
        key: &HeaderValue,
        album: &str,
        id: &str,
    ) -> Result<Cleanup, String> {
        let request = self
            .client
            .delete(self.url(&format!("albums/{album}/assets")))
            .header("x-api-key", key)
            .json(&json!({"ids":[id]}));
        let results: Vec<CleanupResult> = decode_json(send(request, StatusCode::OK)?)?;
        match results.as_slice() {
            [result] if result.id == id => match (result.success, result.error.as_deref()) {
                (true, None) => Ok(Cleanup::Removed),
                (false, Some("not_found")) => Ok(Cleanup::Absent),
                (false, Some("no_permission")) => Ok(Cleanup::Denied),
                _ => Err("album removal did not confirm its outcome".into()),
            },
            _ => Err("invalid album removal response".into()),
        }
    }

    fn get<T: DeserializeOwned>(&self, key: &HeaderValue, path: &str) -> Result<T, String> {
        self.read_json(|| self.client.get(self.url(path)).header("x-api-key", key))
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.origin.clone();
        url.set_path(&format!("/api/{path}"));
        url
    }

    fn read_json<T: DeserializeOwned>(
        &self,
        request: impl Fn() -> RequestBuilder,
    ) -> Result<T, String> {
        // Immich uses POST for metadata search, but that operation does not mutate assets.
        let mut delays = [200, 400].into_iter();
        loop {
            let failure = match request().timeout(REQUEST_TIMEOUT).send() {
                Ok(response) if response.status() == StatusCode::OK => {
                    return decode_json(response);
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    let reason = format!("HTTP {status}");
                    if !matches!(status, 408 | 500 | 502 | 503 | 504) {
                        return Err(reason);
                    }
                    reason
                }
                Err(error) if error.is_connect() || error.is_timeout() => {
                    "connection failed or timed out".into()
                }
                Err(_) => return Err("HTTP request failed".into()),
            };
            let Some(delay) = delays.next() else {
                return Err(failure);
            };
            thread::sleep(Duration::from_millis(delay));
        }
    }
}

fn album_search(album: &str, size: usize) -> serde_json::Value {
    // Immich's album count covers only non-trashed timeline and archived members.
    json!({
        "filter": {
            "albumIds": {"any":[album]},
            "visibility": {"in":["timeline", "archive"]},
            "trashedAt": {"eq":null}
        },
        "size": size,
        "withStacked": true,
        "orderBy": {"field":"fileCreatedAt", "direction":"asc"}
    })
}

fn send(request: RequestBuilder, expected: StatusCode) -> Result<Response, String> {
    let response = request.send().map_err(|_| "HTTP request failed")?;
    if response.status() != expected {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    Ok(response)
}

fn decode_json<T: DeserializeOwned>(response: Response) -> Result<T, String> {
    if response
        .content_length()
        .is_some_and(|size| size > MAX_RESPONSE)
    {
        return Err("response too large".into());
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read response body")?;
    if bytes.len() as u64 > MAX_RESPONSE {
        return Err("response too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid API response".into())
}
