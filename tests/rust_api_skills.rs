#![cfg(all(feature = "daemon", windows))]
//! Skill import API (T7 phase 1, routes). The desktop uploads a ZIP bundle,
//! the daemon validates and stores it, projects bind versions explicitly, and
//! a bound version cannot be deleted. Every rejection is a stable code; the
//! response never echoes bundle content or paths.
use agentranch::{
    api::{
        backend::Backend,
        bridge::{BridgeWake, ServiceBridge},
        http::{
            serve_connection, EventHubAccess, HttpApp, BODY_DEADLINE, BODY_LIMIT, LINGER_DEADLINE,
        },
    },
    config::Mode,
    core::projects::ProjectSnapshot,
    core::skills::SKILL_UPLOAD_LIMIT,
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
        mpsc,
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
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
        gateways: Vec::new(),
        provision_ledger: None,
        remote_sessions: Vec::new(),
        queued_projects: Vec::new(),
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
    /// One message for every connection the server has finished serving.
    finished: mpsc::Receiver<()>,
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
        let (finished, finished_rx) = mpsc::channel();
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
                            let finished = finished.clone();
                            tokio::spawn(async move {
                                let _ = serve_connection(stream, app).await;
                                let _ = finished.send(());
                            });
                        }
                        Ok(Err(_)) => break,
                        Err(_) => continue,
                    }
                }
            });
        });
        Self { addr, state_dir, stop, finished: finished_rx, owner: Some(owner), server: Some(server) }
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

#[test]
fn desktop_http_backend_can_manage_project_skills() {
    use agentranch::api::client::HttpBackend;

    let project = Uuid::new_v4();
    let server = TestServer::start(&[project]);
    // Drop the server first so its event stream closes before the client joins its reader.
    let mut backend = HttpBackend::connect(&format!("http://{}", server.addr), None).unwrap();
    let _server = server;
    let input = tempfile::tempdir().unwrap();
    let path = input.path().join("local-only.zip");
    std::fs::write(&path, bundle("desktop-skill", &[])).unwrap();

    let mut complete = |command| {
        let id = backend.try_submit(command).expect("skill command accepted by HTTP backend");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(receipt) = backend.drain_updates().1.into_iter().find(|r| r.request_id == id) {
                break receipt.result;
            }
            assert!(Instant::now() < deadline, "no skill command receipt for {id}");
            thread::sleep(Duration::from_millis(10));
        }
    };

    assert_eq!(complete(UiCommand::SkillsList).unwrap()["skills"], json!([]));
    let imported = complete(UiCommand::SkillImport { path }).unwrap();
    let id = imported["skill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(complete(UiCommand::SkillsList).unwrap()["skills"][0]["id"], id);
    let detail = complete(UiCommand::SkillDetail { id: id.clone() }).unwrap();
    assert!(detail["skill"]["skill_md"].as_str().unwrap().contains("# desktop-skill"));

    let project_id = project.to_string();
    complete(UiCommand::ProjectSkillsBind { project_id: project_id.clone(), skills: vec![(id.clone(), false)] }).unwrap();
    assert_eq!(complete(UiCommand::ProjectSkills { project_id: project_id.clone() }).unwrap()["skills"],
        json!([{"id": id, "confirm_private": false}]));
    assert_eq!(complete(UiCommand::SkillDelete { id: id.clone() }).unwrap_err().code, "skill_in_use");
    complete(UiCommand::ProjectSkillsBind { project_id, skills: vec![] }).unwrap();
    assert_eq!(complete(UiCommand::SkillDelete { id }).unwrap()["deleted"], true);
    assert_eq!(complete(UiCommand::SkillsList).unwrap()["skills"], json!([]));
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
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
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
        self.write_head(method, path, content_type, declared, true);
    }

    /// The same head without "Connection: close", as a client that means to
    /// reuse the connection sends it.
    fn send_head_reusing(&mut self, method: &str, path: &str, content_type: Option<&str>, declared: usize) {
        self.write_head(method, path, content_type, declared, false);
    }

    fn write_head(
        &mut self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        declared: usize,
        close: bool,
    ) {
        let mut request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if close {
            request.push_str("Connection: close\r\n");
        }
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
        HttpResponse { status, headers, body }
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

/// Puts a request on the wire in pieces, each one later than the server needs
/// to parse what came before it: the head goes alone, then every body segment
/// after a pause. This is what a client that writes the head and the body
/// separately, a slow link, or an upload still in progress produces. The
/// connection is returned once the server has had time to act on all of it.
fn send_in_pieces(server: &TestServer, method: &str, path: &str, segments: &[&[u8]]) -> Conn {
    let total: usize = segments.iter().map(|segment| segment.len()).sum();
    let mut conn = Conn::connect(server.addr);
    // Without this a small head and body written back to back can still be
    // coalesced by the stack, which would make the test pass for the wrong reason.
    conn.stream.set_nodelay(true).unwrap();
    conn.stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {total}\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    for segment in segments {
        // Long enough for the server to parse what it has and reach the point
        // where it must decide what to do about the rest of the request.
        thread::sleep(Duration::from_millis(50));
        // A write error is not this helper's claim; the answer is, and a server
        // that gave up on the request shows that on the caller's read.
        let _ = conn.stream.write_all(segment);
    }
    // The caller does not read the answer the instant the request is written.
    // Anything the server still does to the connection after answering — such
    // as closing it under bytes that follow — happens in this window, and must
    // not take the answer away.
    thread::sleep(Duration::from_millis(50));
    conn
}

#[test]
fn an_unknown_project_binding_answers_a_client_whose_body_arrives_late() {
    // The project lookup answers 404 from published state, before the binding
    // body is read. A split request used to lose that 404 to a connection
    // abort: the client saw a reset instead of the status it was owed.
    let server = TestServer::start(&[]);
    let unknown = format!("/v1/projects/{}/skills", Uuid::new_v4());
    let mut conn = send_in_pieces(&server, "PUT", &unknown, &[br#"{"skills":[]}"#]);
    let response = conn.read_response();
    assert_eq!(response.status, 404, "{:?}", response.json());
    assert_eq!(response.error_code(), "not_found");
}

#[test]
fn an_upload_refused_by_media_type_is_delivered_while_its_body_is_still_arriving() {
    // The media-type check refuses an upload from its head alone, while the
    // bundle is still on its way. A bundle can be as large as the upload cap,
    // several times the JSON body limit, so the server has to keep taking the
    // body in up to that cap: giving up on it earlier closes the connection
    // under the bytes that follow, and the refusal is lost.
    let server = TestServer::start(&[]);
    let body = vec![0u8; 2 * 1024 * 1024];
    let (first, rest) = body.split_at(3 * 512 * 1024);
    let mut conn = send_in_pieces(&server, "POST", "/v1/skills", &[first, rest]);
    let response = conn.read_response();
    assert_eq!(response.status, 415, "{:?}", response.json());
    assert_eq!(response.error_code(), "unsupported_media_type");
    assert!(server.get("/v1/skills").json()["skills"].as_array().unwrap().is_empty());
}

#[test]
fn a_body_that_never_finishes_does_not_hold_the_answer_past_the_deadline() {
    // Waiting for a body the route never asked for has to stay bounded. A
    // client that stops sending half way still gets its answer once the body
    // deadline passes, instead of holding the connection open indefinitely.
    let server = TestServer::start(&[]);
    let unknown = format!("/v1/projects/{}/skills", Uuid::new_v4());
    let mut conn = Conn::connect(server.addr);
    conn.stream.set_nodelay(true).unwrap();
    // Declares 13 bytes and sends the first 7; the rest never comes.
    conn.send_head("PUT", &unknown, Some("application/json"), 13);
    conn.stream.write_all(br#"{"skill"#).unwrap();
    let started = Instant::now();
    let response = conn.read_response();
    assert_eq!(response.status, 404, "{:?}", response.json());
    assert!(
        started.elapsed() < BODY_DEADLINE + Duration::from_secs(3),
        "answer took {:?}, past the body deadline {:?}",
        started.elapsed(),
        BODY_DEADLINE
    );
}

#[test]
fn an_early_answer_leaves_the_connection_usable_for_the_next_request() {
    // hyper takes a next request on a connection only once the whole of the
    // previous one has been read. While the body is still on its way, an
    // answer that left it unread cost the client the connection as well: hyper
    // closed the read side, as a pooled client finds out on its next request.
    let server = TestServer::start(&[]);
    let unknown = format!("/v1/projects/{}/skills", Uuid::new_v4());
    let mut conn = send_in_pieces(&server, "PUT", &unknown, &[br#"{"skills":[]}"#]);
    let response = conn.read_response();
    assert_eq!(response.status, 404, "{:?}", response.json());
    // `read_response` keeps the body it read in its buffer; it was written for
    // one response per connection.
    conn.buffer.clear();
    conn.stream.write_all(b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let response = conn.read_response();
    assert_eq!(response.status, 200, "{:?}", response.json());
}

#[test]
fn a_client_offering_to_hold_its_body_is_answered_without_being_asked_for_it() {
    // A client that sends "Expect: 100-continue" holds its body back until
    // the server says "100 Continue" or answers: curl does this for a body
    // over a megabyte, and always when the size is unknown. An answer that
    // does not need the body must not ask for it (RFC 9110 §10.1.1): the
    // client would upload it only to have it thrown away, and a body past the
    // upload cap would again be closed under while it is still arriving.
    let server = TestServer::start(&[]);
    let unknown = format!("/v1/projects/{}/skills", Uuid::new_v4());
    let mut conn = Conn::connect(server.addr);
    let request = format!(
        "PUT {unknown} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: 13\r\nExpect: 100-continue\r\n\r\n"
    );
    conn.stream.write_all(request.as_bytes()).unwrap();
    // The body is never sent: a compliant client waits, and here it must not
    // have to, so the first and only answer has to be the final status.
    let response = conn.read_response();
    assert_eq!(response.status, 404, "{:?}", response.json());
    assert_eq!(response.error_code(), "not_found");
    // The body was never read, so no next request can follow it on this
    // connection: the answer has to say that the connection ends with it.
    assert_eq!(response.header("connection"), Some("close"));
}

/// Writes `head` alone, then every piece of the body after `pause`, and stops
/// at the first piece the connection no longer takes, which is what a server
/// closing under a sender looks like from here. Returns the connection, the
/// answer still unread, and how many pieces went out.
fn send_pieces(server: &TestServer, head: String, pieces: &[&[u8]], pause: Duration) -> (Conn, usize) {
    let mut conn = Conn::connect(server.addr);
    // Without this a small head and body written back to back can still be
    // coalesced by the stack, which would make a test pass for the wrong reason.
    conn.stream.set_nodelay(true).unwrap();
    conn.stream.write_all(head.as_bytes()).unwrap();
    // Long enough for the server to parse the head and decide what to do
    // about the rest of the request.
    thread::sleep(Duration::from_millis(50));
    let mut sent = 0;
    for piece in pieces {
        if conn.stream.write_all(piece).is_err() {
            break;
        }
        sent += 1;
        thread::sleep(pause);
    }
    (conn, sent)
}

#[test]
fn a_command_refused_for_its_size_reaches_a_client_still_sending_it() {
    // The size is refused from Content-Length alone, as soon as the head is
    // in, and no client waits for a verdict before it starts on the body. A
    // sender that was still going used to lose the 413: the connection was
    // closed under it and reset, and what the client saw was a failed send.
    let server = TestServer::start(&[]);
    let head = format!(
        "POST /v1/commands HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        BODY_LIMIT + 512 * 1024
    );
    let piece = vec![0u8; 256 * 1024];
    let (mut conn, sent) = send_pieces(&server, head, &[piece.as_slice(); 3], Duration::from_millis(50));
    let response = conn.read_response();
    assert_eq!(response.status, 413, "{:?} after {sent} of 3 pieces", response.json());
    assert_eq!(response.error_code(), "payload_too_large");
}

#[test]
fn an_upload_refused_for_its_size_reaches_a_client_still_sending_it() {
    // The same refusal on the upload route, whose cap is eight times the
    // command cap: a bundle past it is large enough that its sender is always
    // still going when the refusal leaves.
    let server = TestServer::start(&[]);
    let head = format!(
        "POST /v1/skills HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/zip\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        SKILL_UPLOAD_LIMIT + 1024 * 1024
    );
    let piece = vec![0u8; 256 * 1024];
    let (mut conn, sent) = send_pieces(&server, head, &[piece.as_slice(); 3], Duration::from_millis(50));
    let response = conn.read_response();
    assert_eq!(response.status, 413, "{:?} after {sent} of 3 pieces", response.json());
    assert_eq!(response.error_code(), "payload_too_large");
    assert!(server.get("/v1/skills").json()["skills"].as_array().unwrap().is_empty());
}

#[test]
fn a_slow_sender_above_the_upload_cap_still_gets_its_answer() {
    // Above the cap the server stops waiting for a body once it has taken the
    // cap's worth. A sender that is still going then — a throttled upload, a
    // bundle streamed as it is packed — used to lose its answer: the
    // connection closed under the pieces still on their way.
    let server = TestServer::start(&[]);
    let unknown = Uuid::new_v4();
    let head = format!(
        "PUT /v1/projects/{unknown}/skills HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        SKILL_UPLOAD_LIMIT + 1024 * 1024
    );
    let piece = vec![0u8; 256 * 1024];
    let pieces = [piece.as_slice(); 36];
    let (mut conn, sent) = send_pieces(&server, head, &pieces, Duration::from_millis(5));
    let response = conn.read_response();
    assert_eq!(sent, pieces.len(), "the server stopped taking the body before it was sent");
    assert_eq!(response.status, 404, "{:?}", response.json());
    assert_eq!(response.error_code(), "not_found");
}

#[test]
fn a_body_too_slow_to_finish_still_gets_its_refusal() {
    // A route gives up on its body at the body deadline and answers 400 while
    // the client is still sending. That answer used to be lost the same way,
    // and because the connection ends with it, it has to say so: a pooled
    // client would otherwise put its next request on a connection whose
    // remaining life is spent discarding whatever arrives.
    let server = TestServer::start(&[]);
    let mut conn = Conn::connect(server.addr);
    conn.stream.set_nodelay(true).unwrap();
    // Declares 40 bytes that arrive one every 250 ms: the deadline passes first.
    conn.send_head_reusing("POST", "/v1/commands", Some("application/json"), 40);
    conn.stream.write_all(b"{").unwrap();
    let started = Instant::now();
    let mut sent = 1;
    while started.elapsed() < BODY_DEADLINE + Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(250));
        if conn.stream.write_all(b" ").is_err() {
            break;
        }
        sent += 1;
    }
    let response = conn.read_response();
    assert_eq!(response.status, 400, "{:?} after {sent} of 40 bytes", response.json());
    assert_eq!(response.error_code(), "bad_request");
    assert_eq!(response.header("connection"), Some("close"));
}

#[test]
fn an_answer_that_ends_the_connection_says_so() {
    // hyper has already written an answer's head by the time it finds the
    // request body abandoned, so it closes the connection without the answer
    // saying so, and a client that pools connections reads that as reusable.
    // The answer is the last on its connection and has to say that it is.
    let server = TestServer::start(&[]);
    let mut conn = Conn::connect(server.addr);
    conn.send_head_reusing("POST", "/v1/commands", Some("application/json"), BODY_LIMIT + 1);
    let response = conn.read_response();
    assert_eq!(response.status, 413, "{:?}", response.json());
    assert_eq!(response.header("connection"), Some("close"));
}

#[test]
fn a_client_that_never_closes_does_not_keep_its_connection_open_forever() {
    // The server finishes closing a connection only once its client closes or
    // the linger deadline passes. A client that has its answer, was told the
    // connection ends with it, and still keeps its side open must not hold a
    // server task and a socket for longer than that. All a client can see of
    // the server closing is the half-close that follows its answer, so the end
    // of the server's work is watched on the server: serving the connection
    // has to return.
    let server = TestServer::start(&[]);
    let mut conn = Conn::connect(server.addr);
    conn.send_head_reusing("POST", "/v1/commands", Some("application/json"), BODY_LIMIT + 1);
    let response = conn.read_response();
    assert_eq!(response.status, 413, "{:?}", response.json());
    assert_eq!(response.header("connection"), Some("close"));
    let started = Instant::now();
    // `conn` stays open and sends nothing from here on. A timeout here, not a
    // failed read, is what a server that only lingers looks like.
    let served = server.finished.recv_timeout(LINGER_DEADLINE + Duration::from_secs(3));
    assert!(served.is_ok(), "still being served {} ms after its answer", started.elapsed().as_millis());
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
