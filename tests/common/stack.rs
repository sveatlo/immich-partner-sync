use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

use super::api::Api;
use super::port::loopback_port;

pub struct Stack {
    project: String,
    docker_config: PathBuf,
    api: Option<Api>,
    running: bool,
}

impl Stack {
    pub fn start() -> Self {
        let uuid =
            fs::read_to_string("/proc/sys/kernel/random/uuid").expect("read Linux random UUID");
        let project = format!("immich-contract-{}", uuid.trim());
        let docker_config = std::env::temp_dir().join(&project);
        fs::create_dir(&docker_config).expect("create disposable Docker client config directory");
        let mut stack = Self {
            project,
            docker_config,
            api: None,
            running: false,
        };
        // An empty loopback entry keeps Docker from auto-selecting a host credential helper.
        fs::write(
            stack.docker_config.join("config.json"),
            br#"{"auths":{"127.0.0.1":{}}}"#,
        )
        .expect("configure anonymous registry pulls");
        stack.require_local_engine();
        stack.require_loopback_publish_config();
        stack.running = true;
        let up = stack
            .compose(&["up", "--detach", "--wait", "--wait-timeout", "150"])
            .expect("run local Docker Compose");
        if !up.status.success() {
            let logs = stack
                .compose(&["logs", "--no-color", "--tail", "30"])
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            panic!(
                "{} failed to start:\n{}\n{}",
                stack.project,
                String::from_utf8_lossy(&up.stderr),
                logs
            );
        }
        let port = stack
            .compose(&["port", "server", "2283"])
            .expect("read Docker port");
        assert!(
            port.status.success(),
            "{}: no Immich port published: {}",
            stack.project,
            String::from_utf8_lossy(&port.stderr)
        );
        let binding = String::from_utf8_lossy(&port.stdout);
        let port = loopback_port(&binding).unwrap_or_else(|| {
            panic!(
                "{} must report a numeric 127.0.0.1 port, got {binding:?}",
                stack.project
            )
        });
        let api = Api::local(port);
        let version = api.get("server/version");
        assert_eq!(version["major"], 4);
        assert_eq!(version["minor"], 0);
        assert_eq!(version["patch"], 1);
        assert_eq!(version.get("prerelease"), Some(&serde_json::Value::Null));
        stack.api = Some(api);
        stack
    }

    pub fn api(&self) -> &Api {
        self.api.as_ref().expect("Immich is not ready")
    }

    pub fn scratch_dir(&self) -> &Path {
        &self.docker_config
    }

    pub fn stop(mut self) {
        assert!(self.down(), "could not clean up {}", self.project);
    }

    fn require_local_engine(&self) {
        let version = self
            .docker()
            .args(["version", "--format", "{{.Server.Version}}"])
            .output()
            .expect("query local Docker Engine version");
        assert!(
            version.status.success(),
            "local Docker Engine unavailable: {}",
            String::from_utf8_lossy(&version.stderr)
        );
        let version = String::from_utf8_lossy(&version.stdout);
        let major = version
            .trim()
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok());
        // Older Docker releases can expose loopback-published ports to the LAN.
        assert!(
            major.is_some_and(|major| major >= 28),
            "Docker Engine 28 or newer required, got {version:?}"
        );
    }

    fn require_loopback_publish_config(&self) {
        // Compose's port command reports only the first matching binding.
        let output = self
            .compose(&["config", "--format", "json"])
            .expect("render local Docker Compose configuration");
        assert!(
            output.status.success(),
            "could not render Compose configuration: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let config = serde_json::from_slice(&output.stdout).expect("decode Compose configuration");
        assert!(
            has_single_loopback_publish(&config),
            "Compose must publish only server TCP port 2283 on an ephemeral 127.0.0.1 port"
        );
    }

    fn docker(&self) -> Command {
        let mut command = Command::new("docker");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .arg("--config")
            .arg(&self.docker_config)
            .args(["--host", "unix:///var/run/docker.sock"]);
        command
    }

    fn compose(&self, args: &[&str]) -> io::Result<Output> {
        self.docker()
            .args([
                "compose",
                "--env-file",
                "/dev/null",
                "--project-name",
                &self.project,
            ])
            .args([
                "--file",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/integration/compose.yaml"
                ),
            ])
            .args(args)
            .output()
    }

    fn down(&mut self) -> bool {
        let error = match self.compose(&["down", "--volumes"]) {
            Ok(result) if result.status.success() => {
                self.running = false;
                return true;
            }
            Ok(result) => String::from_utf8_lossy(&result.stderr).into_owned(),
            Err(error) => error.to_string(),
        };
        eprintln!("{} cleanup failed: {error}", self.project);
        false
    }
}

fn has_single_loopback_publish(config: &Value) -> bool {
    let Some(services) = config["services"].as_object() else {
        return false;
    };
    services.contains_key("server")
        && services.iter().all(|(name, service)| {
            if !service.is_object() || !service["network_mode"].is_null() {
                return false;
            }
            let ports = &service["ports"];
            if name != "server" {
                return ports.is_null() || ports.as_array().is_some_and(Vec::is_empty);
            }
            let scale = &service["scale"];
            let replicas = &service["deploy"]["replicas"];
            (scale.is_null() || scale == 1)
                && (replicas.is_null() || replicas == 1)
                && matches!(ports.as_array().map(Vec::as_slice), Some([port])
                    if port["host_ip"] == "127.0.0.1"
                        && port["protocol"] == "tcp"
                        && port["target"] == 2283
                        && (port["published"].is_null() || port["published"] == "0"))
        })
}

#[test]
fn rejects_unexpected_compose_publishes() {
    use serde_json::json;

    let valid = json!({"services": {
        "server": {"ports": [{"host_ip":"127.0.0.1", "target":2283, "protocol":"tcp"}]},
        "database": {},
        "redis": {}
    }});
    assert!(has_single_loopback_publish(&valid));
    let mut explicit_auto = valid.clone();
    explicit_auto["services"]["server"]["ports"][0]["published"] = json!("0");
    assert!(has_single_loopback_publish(&explicit_auto));

    let mut extra_binding = valid.clone();
    extra_binding["services"]["server"]["ports"]
        .as_array_mut()
        .unwrap()
        .push(json!({"host_ip":"0.0.0.0", "target":2283, "protocol":"tcp"}));
    assert!(!has_single_loopback_publish(&extra_binding));

    let mut other_service = valid.clone();
    other_service["services"]["database"]["ports"] = json!([{"target":5432, "protocol":"tcp"}]);
    assert!(!has_single_loopback_publish(&other_service));

    let mut host_network = valid.clone();
    host_network["services"]["redis"]["network_mode"] = json!("host");
    assert!(!has_single_loopback_publish(&host_network));

    let mut replicated = valid.clone();
    replicated["services"]["server"]["deploy"] = json!({"replicas":2});
    assert!(!has_single_loopback_publish(&replicated));

    for (field, wrong) in [
        ("host_ip", json!("0.0.0.0")),
        ("target", json!(2284)),
        ("protocol", json!("udp")),
        ("published", json!("2283")),
    ] {
        let mut config = valid.clone();
        config["services"]["server"]["ports"][0][field] = wrong;
        assert!(
            !has_single_loopback_publish(&config),
            "accepted invalid {field}"
        );
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if self.running {
            self.down();
        }
        if let Err(error) = fs::remove_dir_all(&self.docker_config) {
            eprintln!(
                "could not remove Docker config for {}: {error}",
                self.project
            );
        }
    }
}
