use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder, Response, multipart};
use reqwest::header::HeaderValue;
use reqwest::{Method, Url, redirect};
use serde_json::{Value, json};

use super::media::{CAPTURED, Media};

#[derive(Clone)]
pub struct Api {
    client: Client,
    origin: Url,
    auth: Option<(&'static str, HeaderValue)>,
}

impl Api {
    pub(super) fn local(port: u16) -> Self {
        assert_ne!(port, 0);
        Self {
            client: Client::builder()
                .no_proxy()
                .redirect(redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .expect("build local HTTP client"),
            origin: Url::parse(&format!("http://127.0.0.1:{port}")).expect("local Immich origin"),
            auth: None,
        }
    }

    pub fn origin(&self) -> &Url {
        &self.origin
    }

    fn authenticated(&self, name: &'static str, value: &str) -> Self {
        let mut value = HeaderValue::from_str(value).expect("valid credential header");
        value.set_sensitive(true);
        Self {
            auth: Some((name, value)),
            ..self.clone()
        }
    }

    fn request(&self, method: Method, path: &str, query: &[(&str, &str)]) -> RequestBuilder {
        let mut url = self.origin.clone();
        url.set_path(&format!("/api/{path}"));
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query.iter().copied());
        }
        let request = self.client.request(method, url);
        if let Some((name, value)) = &self.auth {
            request.header(*name, value.clone())
        } else {
            request
        }
    }

    fn expect_response(request: RequestBuilder, status: u16, endpoint: &str) -> Response {
        let response = request
            .send()
            .unwrap_or_else(|error| panic!("{endpoint}: {error}"));
        assert_eq!(
            response.status().as_u16(),
            status,
            "unexpected status for {endpoint}"
        );
        response
    }

    fn send_json(&self, method: Method, path: &str, body: Option<Value>, status: u16) -> Response {
        let endpoint = format!("{method} {path}");
        let request = self.request(method, path, &[]);
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        Self::expect_response(request, status, &endpoint)
    }

    pub fn expect(&self, method: Method, path: &str, body: Option<Value>, status: u16) {
        self.send_json(method, path, body, status);
    }

    pub fn json(&self, method: Method, path: &str, body: Value, status: u16) -> Value {
        self.send_json(method, path, Some(body), status)
            .json()
            .expect("decode Immich JSON response")
    }

    pub fn get(&self, path: &str) -> Value {
        self.get_with_query(path, &[])
    }

    pub fn get_with_query(&self, path: &str, query: &[(&str, &str)]) -> Value {
        Self::expect_response(self.request(Method::GET, path, query), 200, path)
            .json()
            .expect("decode Immich JSON response")
    }

    pub fn bytes(&self, path: &str, query: &[(&str, &str)]) -> Vec<u8> {
        Self::expect_response(self.request(Method::GET, path, query), 200, path)
            .bytes()
            .expect("read media bytes")
            .to_vec()
    }

    pub fn album(&self, name: &str, ids: &[&str]) -> String {
        let created = self.json(
            Method::POST,
            "albums",
            json!({"albumName":name,"assetIds":ids}),
            201,
        );
        text(&created["id"]).to_owned()
    }

    pub fn upload_response(
        &self,
        media: &Media,
        visibility: Option<&str>,
        motion: Option<&str>,
        status: u16,
    ) -> Value {
        let mut form = multipart::Form::new()
            .text("fileCreatedAt", CAPTURED)
            .text("fileModifiedAt", CAPTURED)
            .part(
                "assetData",
                multipart::Part::bytes(media.bytes.clone())
                    .file_name(media.name)
                    .mime_str(media.mime)
                    .expect("media MIME type"),
            );
        if let Some(visibility) = visibility {
            form = form.text("visibility", visibility.to_owned());
        }
        if let Some(motion) = motion {
            form = form.text("livePhotoVideoId", motion.to_owned());
        }
        let response = Self::expect_response(
            self.request(Method::POST, "assets", &[]).multipart(form),
            status,
            "POST assets",
        );
        response.json().expect("decode upload response")
    }

    pub fn upload(&self, media: &Media, visibility: Option<&str>, motion: Option<&str>) -> String {
        let response = self.upload_response(media, visibility, motion, 201);
        assert_eq!(response["status"], "created");
        text(&response["id"]).to_owned()
    }

    pub fn wait_for_asset(&self, id: &str, ready: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let path = format!("assets/{id}");
        loop {
            if ready(&self.get(&path)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for asset processing: {id}"
            );
            thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn timeline(&self) -> Vec<(String, Option<String>)> {
        let buckets = self.get_with_query("timeline/buckets", &[("visibility", "timeline")]);
        rows(&buckets)
            .iter()
            .flat_map(|bucket| {
                let time = text(&bucket["timeBucket"]);
                let response = self.get_with_query(
                    "timeline/bucket",
                    &[("visibility", "timeline"), ("timeBucket", time)],
                );
                let ids = rows(&response["id"]);
                let clips = rows(&response["livePhotoVideoId"]);
                assert_eq!(ids.len(), clips.len());
                ids.iter()
                    .zip(clips)
                    .map(|(id, clip)| {
                        (
                            text(id).to_owned(),
                            if clip.is_null() {
                                None
                            } else {
                                Some(text(clip).to_owned())
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

pub struct Account {
    pub session: Api,
    pub id: String,
}

impl Account {
    pub fn seed(api: &Api) -> (Self, Self) {
        let password = "disposable-synthetic-password";
        let a_email = "partner-a@example.test";
        let b_email = "partner-b@example.test";
        api.expect(
            Method::POST,
            "auth/admin-sign-up",
            Some(json!({"email":a_email,"name":"Partner A","password":password})),
            201,
        );
        let a = Self::login(api, a_email, password, true);
        a.session.expect(Method::POST, "admin/users", Some(json!({"email":b_email,"name":"Partner B","password":password,"shouldChangePassword":false,"notify":false})), 201);
        let b = Self::login(api, b_email, password, false);
        assert_ne!(a.id, b.id);
        (a, b)
    }

    fn login(api: &Api, email: &str, password: &str, is_admin: bool) -> Self {
        let response = api.json(
            Method::POST,
            "auth/login",
            json!({"email":email,"password":password}),
            201,
        );
        assert_eq!(response["isAdmin"], is_admin);
        Self {
            session: api.authenticated(
                "authorization",
                &format!("Bearer {}", text(&response["accessToken"])),
            ),
            id: text(&response["userId"]).to_owned(),
        }
    }

    pub fn key(&self, permissions: &[&str]) -> Api {
        self.session
            .authenticated("x-api-key", &self.key_secret(permissions))
    }

    pub fn key_secret(&self, permissions: &[&str]) -> String {
        let response = self.session.json(
            Method::POST,
            "api-keys",
            json!({"name":"contract probe","permissions":permissions}),
            201,
        );
        let mut granted: Vec<_> = rows(&response["permissions"]).iter().map(text).collect();
        let mut expected = permissions.to_vec();
        granted.sort_unstable();
        expected.sort_unstable();
        assert_eq!(granted, expected);
        text(&response["secret"]).to_owned()
    }
}

pub fn rows(value: &Value) -> &[Value] {
    value.as_array().expect("expected a JSON array")
}

pub fn text(value: &Value) -> &str {
    value.as_str().expect("expected a JSON string")
}
