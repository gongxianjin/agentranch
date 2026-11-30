#![cfg(all(feature = "daemon", windows))]
//! Skill import API (T7 phase 1, routes). The desktop uploads a ZIP bundle,
//! the daemon validates and stores it, projects bind versions explicitly, and
//! a bound version cannot be deleted. Every rejection is a stable code; the
//! response never echoes bundle content or paths.
use agentranch::{
    api::{
        backend::Backend,
        bridge::{BridgeWake, ServiceBridge},
        http::{serve_connection, EventHubAccess, HttpApp},
    },
    config::Mode,
    core::projects::ProjectSnapshot,
    core::service::{
        AppSnapshot, CommandResult, LiveOutputEvent, Readiness, SubmitError, UiCommand,
    },
};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use uuid::Uuid;

// ---- minimal ZIP writer (stored entries only) ----------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn build(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0x0800_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0x21_u16.to_le_bytes());
        out.extend_from_slice(&crc32(data).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&0x0314_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x21_u16.to_le_bytes());
        central.extend_from_slice(&crc32(data).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&(0o100_644_u32 << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn bundle(name: &str, extra: &[(&str, &[u8])]) -> Vec<u8> {
    let skill_md = format!("---\nname: {name}\ndescription: {name} by the test\n---\n\n# {name}\n\nbody\n");
    let mut files: Vec<(String, &[u8])> = vec![(format!("{name}/SKILL.md"), Box::leak(skill_md.into_bytes().into_boxed_slice()) as &[u8])];
    for (path, data) in extra {
        files.push((format!("{name}/{path}"), data));
    }
    let pairs: Vec<(&str, &[u8])> = files.iter().map(|(path, data)| (path.as_str(), *data)).collect();
    build(&pairs)
}

// ---- daemon harness -----------------------------------------------------

fn project_entry(id: Uuid) -> ProjectSnapshot {
    serde_json::from_value(json!({
        "id": id.to_string(),
        "name": "skills-fixture",
        "phase": "confirmed",
        "document": null,
        "tasks": [],
        "actions": [],
        "blockers": [],
        "can_confirm": true,
        "can_split": false,
        "can_start": false,
        "can_test": false,
        "can_repair": false,
        "can_accept": false
    }))
    .unwrap()
}

fn snapshot_with_projects(projects: &[Uuid]) -> AppSnapshot {
    AppSnapshot {
        mode: Mode::Real,
        role: "api-skills-test".into(),
        readiness: Readiness::NotReady,
        actor: None,
        observed_at: 0,
        running: true,
        dependencies: vec![],
        runs: vec![],
        nodes: vec![],
        approvals: vec![],
        errors: vec![],
        unfinished: 0,
        projects: projects.iter().copied().map(project_entry).collect(),
        gateway: None,
        provision_ledger: None,
    }
}

struct FakeInner {
    snapshot: Mutex<Arc<AppSnapshot>>,
}

#[derive(Clone)]
struct FakeBackend {
    inner: Arc<FakeInner>,
}

impl FakeBackend {
    fn with_projects(projects: &[Uuid]) -> Self {
        Self { inner: Arc::new(FakeInner { snapshot: Mutex::new(Arc::new(snapshot_with_projects(projects))) }) }
    }
}

impl Backend for FakeBackend {
    fn try_submit(&self, _command: UiCommand) -> Result<u64, SubmitError> {
        Ok(1)
    }
    fn drain_updates(&mut self) -> (Vec<LiveOutputEvent>, Vec<CommandResult>) {
        (Vec::new(), Vec::new())
    }
    fn snapshot(&mut self) -> Arc<AppSnapshot> {
        self.inner.snapshot.lock().unwrap().clone()
    }
    fn disconnect(&self) {}
}

struct TestServer {
    addr: SocketAddr,
    state_dir: PathBuf,
    stop: Arc<AtomicBool>,
    owner: Option<JoinHandle<()>>,
    server: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start(projects: &[Uuid]) -> Self {
        // The state root lives under the checkout `target/`, never AppData.
        let state_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("api-skills-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&state_dir).unwrap();
        let fake = FakeBackend::with_projects(projects);
        let stop = Arc::new(AtomicBool::new(false));
        let wake = BridgeWake::new();
        let mut bridge = ServiceBridge::with_wake(Box::new(fake), wake);
        let client = Arc::new(bridge.client());
        let events = Arc::new(EventHubAccess::new(bridge.hub()));
        let app = Arc::new(
            HttpApp::new(Mode::Real, client, events)
                .with_heartbeat_interval(Duration::from_secs(15))
                .with_state_dir(state_dir.clone()),
        );
        let owner_stop = stop.clone();
        let owner = thread::spawn(move || {
            while !owner_stop.load(SeqCst) {
                bridge.poll();
                bridge.wait_for_wakeup(Duration::from_millis(20));
            }
            bridge.poll();
        });
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let server_stop = stop.clone();
        let server = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    if server_stop.load(SeqCst) {
                        break;
                    }
                    match tokio::time::timeout(Duration::from_millis(50), listener.accept()).await {
                        Ok(Ok((stream, _))) => {
                            let app = app.clone();
                            tokio::spawn(async move {
                                let _ = serve_connection(stream, app).await;
                            });
                        }
                        Ok(Err(_)) => break,
                        Err(_) => continue,
                    }
                }
            });
        });
        Self { addr, state_dir, stop, owner: Some(owner), server: Some(server) }
    }

    /// The same directory the manager's dispatch-time resolver reads.
    fn state_dir(&self) -> &std::path::Path {
        &self.state_dir
    }

    fn request(&self, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) -> HttpResponse {
        let mut conn = Conn::connect(self.addr);
        conn.send(method, path, content_type, body);
        conn.read_response()
    }

    fn get(&self, path: &str) -> HttpResponse {
        self.request("GET", path, None, b"")
    }

    fn put_json(&self, path: &str, body: &Value) -> HttpResponse {
        self.request("PUT", path, Some("application/json"), &serde_json::to_vec(body).unwrap())
    }

    fn upload(&self, zip: &[u8]) -> HttpResponse {
        self.request("POST", "/v1/skills", Some("application/zip"), zip)
    }

    /// Declares an oversized content length without sending the body: the
    /// server must refuse from the header alone, before reading anything.
    fn upload_declaring(&self, declared: usize) -> HttpResponse {
        let mut conn = Conn::connect(self.addr);
        conn.send_head("POST", "/v1/skills", Some("application/zip"), declared);
        conn.read_response()
    }

    fn delete(&self, path: &str) -> HttpResponse {
        self.request("DELETE", path, None, b"")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
        if let Some(owner) = self.owner.take() {
            let _ = owner.join();
        }
        // Each test builds its own `target/api-skills-<uuid>` store and nothing
        // else removes it; without this the directory grows one root per run for
        // the life of the checkout. The store is fully read back inside each
        // test, so deleting it here loses nothing. `remove_dir_all` tolerates a
        // missing path, so a double drop or an early failure is harmless.
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

struct Conn {
    stream: TcpStream,
    buffer: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn error_code(&self) -> String {
        self.json()["error"]["code"].as_str().unwrap_or("").to_owned()
    }
}

impl Conn {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        Self { stream, buffer: Vec::new() }
    }

    fn send(&mut self, method: &str, path: &str, content_type: Option<&str>, body: &[u8]) {
        self.send_head(method, path, content_type, body.len());
        self.stream.write_all(body).unwrap();
    }

    fn send_head(&mut self, method: &str, path: &str, content_type: Option<&str>, declared: usize) {
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(content_type) = content_type {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        request.push_str(&format!("Content-Length: {declared}\r\n\r\n"));
        self.stream.write_all(request.as_bytes()).unwrap();
    }

    fn read_response(&mut self) -> HttpResponse {
        let head_end = loop {
            if let Some(position) = find_subslice(&self.buffer, b"\r\n\r\n") {
                break position;
            }
            let mut chunk = [0u8; 8192];
            let count = self.stream.read(&mut chunk).unwrap();
            if count == 0 {
                panic!("connection closed before response head");
            }
            self.buffer.extend_from_slice(&chunk[..count]);
        };
        let head = String::from_utf8(self.buffer[..head_end].to_vec()).unwrap();
        self.buffer.drain(..head_end + 4);
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(": ").map(|(key, value)| (key.to_owned(), value.to_owned())))
            .collect();
        let length = headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.parse::<usize>().unwrap())
            .unwrap_or(0);
        while self.buffer.len() < length {
            let mut chunk = [0u8; 8192];
            let count = self.stream.read(&mut chunk).unwrap();
            if count == 0 {
                break;
            }
            self.buffer.extend_from_slice(&chunk[..count]);
        }
        let body = self.buffer[..length.min(self.buffer.len())].to_vec();
        HttpResponse { status, body }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

// ---- tests --------------------------------------------------------------

#[test]
fn upload_lists_gets_and_previews_the_skill() {
    let server = TestServer::start(&[]);
    let response = server.upload(&bundle("demo", &[("EVIDENCE.md", b"ran\n")]));
    assert_eq!(response.status, 200, "{:?}", response.json());
    let skill = &response.json()["skill"];
    assert_eq!(skill["name"], "demo");
    assert_eq!(skill["class"], "public");
    let id = skill["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("demo@"), "{id}");
    assert_eq!(id.len(), "demo@".len() + 12);
    assert!(skill["files"].as_array().unwrap().iter().any(|file| file["path"] == "SKILL.md"));

    let listed = server.get("/v1/skills");
    assert_eq!(listed.status, 200);
    assert_eq!(listed.json()["skills"].as_array().unwrap().len(), 1);
    assert_eq!(listed.json()["skills"][0]["id"], id);

    let detail = server.get(&format!("/v1/skills/{id}"));
    assert_eq!(detail.status, 200, "{:?}", detail.json());
    assert_eq!(detail.json()["skill"]["id"], id);
    assert!(detail.json()["skill"]["skill_md"].as_str().unwrap().contains("# demo"));

    // Re-importing the same bytes is idempotent: one entry, same id.
    let again = server.upload(&bundle("demo", &[("EVIDENCE.md", b"ran\n")]));
    assert_eq!(again.json()["skill"]["id"], id);
    assert_eq!(server.get("/v1/skills").json()["skills"].as_array().unwrap().len(), 1);
}

#[test]
fn upload_rejects_wrong_content_type_and_oversized_body() {
    let server = TestServer::start(&[]);
    let wrong = server.request("POST", "/v1/skills", Some("application/json"), b"{}");
    assert_eq!(wrong.status, 415);
    // One byte over the 8 MiB upload cap, with a content length the server can
    // refuse before reading.
    let response = server.upload_declaring(8 * 1024 * 1024 + 1);
    assert_eq!(response.status, 413);
}

#[test]
fn malformed_bundles_answer_with_stable_codes() {
    let server = TestServer::start(&[]);
    let junk = server.upload(b"this is not a zip file at all");
    assert_eq!(junk.status, 422);
    assert_eq!(junk.error_code(), "bad_zip");
    // A structurally valid zip without SKILL.md.
    let missing = build(&[("demo/notes.txt", b"hello")]);
    let response = server.upload(&missing);
    assert_eq!(response.status, 422);
    assert_eq!(response.error_code(), "missing_skill_md");
    // The rejection leaves no stored state behind.
    assert!(server.get("/v1/skills").json()["skills"].as_array().unwrap().is_empty());
}

#[test]
fn delete_removes_only_known_wellformed_ids() {
    let server = TestServer::start(&[]);
    let id = server.upload(&bundle("demo", &[])).json()["skill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(server.delete(&format!("/v1/skills/{id}")).status, 200);
    assert_eq!(server.get(&format!("/v1/skills/{id}")).status, 404);
    assert_eq!(server.delete(&format!("/v1/skills/{id}")).status, 404);
    let malformed = server.delete("/v1/skills/demo");
    assert_eq!(malformed.status, 422);
    assert_eq!(malformed.error_code(), "bad_id");
}

#[test]
fn project_binding_round_trips_and_blocks_deletion() {
    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    let id = server.upload(&bundle("demo", &[])).json()["skill"]["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/projects/{project}/skills");
    // Empty by default.
    assert!(server.get(&path).json()["skills"].as_array().unwrap().is_empty());
    let put = server.put_json(&path, &json!({"skills": [{"id": id, "confirm_private": false}]}));
    assert_eq!(put.status, 200, "{:?}", put.json());
    let stored = server.get(&path).json();
    assert_eq!(stored["skills"][0]["id"], id);
    assert_eq!(stored["skills"][0]["confirm_private"], false);
    // A bound version cannot be deleted.
    let blocked = server.delete(&format!("/v1/skills/{id}"));
    assert_eq!(blocked.status, 409);
    assert_eq!(blocked.error_code(), "skill_in_use");
    // Unknown skill ids and unknown projects are refused.
    let unknown = server.put_json(&path, &json!({"skills": [{"id": "ghost@0123456789ab"}]}));
    assert_eq!(unknown.status, 422);
    assert_eq!(unknown.error_code(), "unknown_skill");
    let other = format!("/v1/projects/{}/skills", Uuid::new_v4());
    assert_eq!(server.get(&other).status, 404);
    assert_eq!(server.put_json(&other, &json!({"skills": []})).status, 404);
}

/// Bind through a non-canonical UUID form and prove the manager's resolver —
/// the one dispatch actually runs — sees the same binding. A binding written
/// anywhere else would report success and inject nothing.
#[test]
fn a_non_canonical_uuid_binds_the_store_the_manager_reads() {
    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    let id = server.upload(&bundle("demo", &[])).json()["skill"]["id"].as_str().unwrap().to_owned();
    let shouted = project.to_string().to_uppercase();
    let put = server.put_json(&format!("/v1/projects/{shouted}/skills"), &json!({"skills": [{"id": id}]}));
    assert_eq!(put.status, 200, "{:?}", put.json());

    let resolved = agentranch::core::skills::resolve_project_injection(server.state_dir(), &project.to_string())
        .expect("the manager can resolve what the API bound");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].name, "demo");

    // The canonical path answers the same binding and the file sits where the
    // manager looks for it.
    assert_eq!(server.get(&format!("/v1/projects/{project}/skills")).json()["skills"][0]["id"], id);
    assert!(server.state_dir().join("projects").join(project.to_string()).join("skills.json").is_file());
}

/// A stored `SKILL.md` that no longer matches the index is a conflict on
/// preview and a rejection at bind time, never a server error or a silently
/// accepted binding.
#[test]
fn a_tampered_skill_file_is_refused_by_preview_and_binding() {
    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    let skill = server.upload(&bundle("demo", &[])).json()["skill"].clone();
    let id = skill["id"].as_str().unwrap().to_owned();
    let name = skill["name"].as_str().unwrap();
    let version = &skill["sha256"].as_str().unwrap()[..12];
    std::fs::write(server.state_dir().join(name).join(version).join("SKILL.md"), "tampered\n").unwrap();

    let detail = server.get(&format!("/v1/skills/{id}"));
    assert_eq!(detail.status, 409, "{:?}", detail.json());
    assert_eq!(detail.error_code(), "skill_file_changed");

    let put = server.put_json(&format!("/v1/projects/{project}/skills"), &json!({"skills": [{"id": id}]}));
    assert_eq!(put.status, 422);
    assert_eq!(put.error_code(), "skill_file_changed");
    assert!(server.get(&format!("/v1/projects/{project}/skills")).json()["skills"].as_array().unwrap().is_empty());
}

/// Store faults are not the client's fault. A corrupt index or an unwritable
/// store must answer 500 `internal` with the same fixed envelope as every
/// other server error, never a 422 "the bundle was rejected" — that code would
/// tell a caller with a perfectly valid bundle to go fix their ZIP.
#[test]
fn a_corrupt_store_index_is_a_server_error_not_a_bundle_rejection() {
    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    std::fs::write(server.state_dir().join("skills.json"), b"{not json").unwrap();

    let upload = server.upload(&bundle("demo", &[]));
    assert_eq!(upload.status, 500, "{:?}", upload.json());
    assert_eq!(upload.error_code(), "internal");
    assert_eq!(server.get("/v1/skills").status, 500);

    let put = server.put_json(
        &format!("/v1/projects/{project}/skills"),
        &json!({"skills": [{"id": "demo@0123456789ab"}]}),
    );
    assert_eq!(put.status, 500, "{:?}", put.json());
    assert_eq!(put.error_code(), "internal");
    // The fault is in the store, not the request: a valid bundle is still not
    // described as rejected, and no path from the state directory is echoed.
    let body = String::from_utf8_lossy(&upload.body).into_owned();
    assert!(!body.contains("skills.json"), "error body leaked a store path: {body}");
}

/// An unwritable store (`skills.json` is a directory, so the open fails) is the
/// same class of fault: 500 `internal`, not a 422 rejection.
#[test]
fn an_unreadable_store_is_a_server_error() {
    let server = TestServer::start(&[]);
    std::fs::create_dir_all(server.state_dir().join("skills.json")).unwrap();

    let upload = server.upload(&bundle("demo", &[]));
    assert_eq!(upload.status, 500, "{:?}", upload.json());
    assert_eq!(upload.error_code(), "internal");
    assert_eq!(server.get("/v1/skills").status, 500);
}

#[test]
fn private_skills_bind_only_with_explicit_confirmation() {
    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    // A secret marker on the bundle content makes it private.
    let zip = bundle("secret-skill", &[("EVIDENCE.md", b"token: ghp_abcdefghijklmnopqrstuvwxyz0123456789\n")]);
    let uploaded = server.upload(&zip);
    let skill = &uploaded.json()["skill"];
    assert_eq!(skill["class"], "private");
    let id = skill["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/projects/{project}/skills");
    let unconfirmed = server.put_json(&path, &json!({"skills": [{"id": id}]}));
    assert_eq!(unconfirmed.status, 422);
    assert_eq!(unconfirmed.error_code(), "private_unconfirmed");
    let confirmed = server.put_json(&path, &json!({"skills": [{"id": id, "confirm_private": true}]}));
    assert_eq!(confirmed.status, 200, "{:?}", confirmed.json());
    assert_eq!(server.get(&path).json()["skills"][0]["confirm_private"], true);
}
