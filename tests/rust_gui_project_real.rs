#![cfg(feature = "gui")]
//! 支柱 1+3 页面级真实端到端（/goal 闭环条件）：GUI 以 HTTP 客户端模式挂在
//! 真实 daemon 上，通过页面命令路径（与按钮同一条 UiCommand 管线）走完
//! provision（真实 SSH 预检 + 资产安装）→ 建项目 → 导入定稿设计 → 确认 →
//! 提交 → 真实模型（glm-5.3-flash）在真实 Worker 上执行 → 页面出现
//! 「任务：已完成」→ 独立账本核验（runs 表 done / admitted / 产物目录）。
//!
//! 后端非 GUI 闭环由 `.test-scripts/project-closure/accept_backend_v041.py`
//! （live8 PASS_HTTP_ORIGINAL_WORKER_MODEL）独立覆盖；本测试补的是 GUI 页面
//! 这一跳。
//!
//! 门控：`AGENTRANCH_REAL_WORKER_PASSWORD` 缺失/为空时干净跳过，不碰网络、
//! 不拉 daemon。凭据来自 note.txt 切片 [175:181]（host/root/密码/base_url/
//! token/model）；密码与 token 永不打印，每轮轮询断言渲染文本不含这两个值
//! （泄漏守卫）。

#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::config::Mode;
use agentranch::core::service::{ProvisionRequest, ServiceOptions, UiCommand};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_PACKAGE_DIR: &str = r"C:\ar-run-e13\ar-0.4.1-release-e13df58e7d5e0041";
const PACKAGE_DIR_ENV: &str = "AGENTRANCH_REAL_PACKAGE_DIR";
const PASSWORD_ENV: &str = "AGENTRANCH_REAL_WORKER_PASSWORD";
const NOTE_FILE_ENV: &str = "AGENTRANCH_REAL_NOTE_FILE";

fn workbench_viewport() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))
}

fn render(app: &mut desktop::Workbench, ctx: &egui::Context) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(workbench_viewport()), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    output
}

fn rendered_text(output: &egui::FullOutput) -> String {
    fn gather(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(s) => { text.push_str(&s.galley.job.text); text.push('\n'); }
            egui::epaint::Shape::Vec(shapes) => for s in shapes { gather(s, text); },
            _ => {}
        }
    }
    let mut text = String::new();
    for shape in &output.shapes { gather(&shape.shape, &mut text); }
    text
}

fn click_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label))
        .unwrap_or_else(|| panic!("missing clickable label {label}; rendered text: {}", rendered_text(&output)));
    for pressed in [true, false] {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(workbench_viewport()),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
    }
}

/// 轮询直到 snapshot 满足条件；每轮渲染并跑泄漏守卫（密码/token 不得出现
/// 在页面文本里）。失败打印页面文本（不含凭据）与守护物（如 provisioning
/// 账本）供诊断。
fn wait_until(app: &mut desktop::Workbench, ctx: &egui::Context, secrets: &[&str],
              deadline: Instant, what: &str, mut satisfied: impl FnMut(&agentranch::core::service::AppSnapshot) -> bool,
              mut guards: impl FnMut(&agentranch::core::service::AppSnapshot) -> Vec<String>) {
    loop {
        app.poll();
        let snapshot = app.snapshot();
        let text = rendered_text(&render(app, ctx));
        for secret in secrets {
            assert!(!text.contains(secret), "credential leak: secret reached rendered UI");
        }
        let failures = guards(&snapshot);
        assert!(failures.is_empty(), "guard tripped while waiting for {what}: {}", failures.join("; "));
        if satisfied(&snapshot) && app.pending_count() == 0 {
            return;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for {what}; rendered text:\n{text}");
        }
        std::thread::sleep(Duration::from_millis(700));
    }
}

fn real_password() -> Option<String> {
    std::env::var(PASSWORD_ENV).ok().filter(|value| !value.trim().is_empty())
}

/// note.txt 切片 [175:181]：host / root / 密码 / base_url / token / model。
/// 与 accept_backend_v041.py 同源同形状断言（values[1]=="root"、
/// values[3].starts_with("https://")）。
fn original_inputs(note: &Path) -> [String; 6] {
    let raw = std::fs::read_to_string(note).expect("note.txt must exist for the live path");
    let lines: Vec<String> = raw.lines().map(|line| line.trim().to_owned()).collect();
    let values: [String; 6] = lines[175..181].to_vec().try_into().expect("note.txt shape");
    assert!(values.iter().all(|value| !value.is_empty()), "original_input_shape_changed");
    assert_eq!(values[1], "root", "original_input_shape_changed");
    assert!(values[3].starts_with("https://"), "original_input_shape_changed");
    values
}

struct TestChild(Child);

impl Drop for TestChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// 页面级真实端到端：GUI → HTTP daemon → 真实 Worker → 真实模型 → 页面 done
/// → 独立账本核验。
#[test]
fn gui_real_project_workflow_reaches_done_on_original_worker() {
    let Some(password) = real_password() else {
        println!("SKIP gui_real_project_workflow: {PASSWORD_ENV} not set (headless/CI path)");
        return;
    };
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let note = std::env::var(NOTE_FILE_ENV).map(PathBuf::from)
        .unwrap_or_else(|_| manifest.join(".test-scripts").join("note.txt"));
    let values = original_inputs(&note);
    let (host, root_user, model_base_url, model_name) =
        (values[0].clone(), values[1].clone(), values[3].clone(), values[5].clone());
    let model_token = values[4].clone();
    let secrets = [password.as_str(), model_token.as_str()];

    let package = std::env::var(PACKAGE_DIR_ENV).map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_PACKAGE_DIR));
    let daemon_exe_path = package.join("agentranchd.exe");
    let aw_cli = package.join("tools").join("assets").join("aw-cli");
    assert!(daemon_exe_path.is_file() && aw_cli.is_file(),
        "package layout missing under {} (extract release zip there first)", package.display());

    let evidence = tempfile::tempdir().unwrap();
    let state = evidence.path().join("daemon-state");
    let stdout_path = evidence.path().join("daemon.stdout.log");
    let stderr_path = evidence.path().join("daemon.stderr.log");

    // 与 accept_backend_v041.py 同款：真实模式、临时端口、剥离 *_proxy。
    let env: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| !name.to_lowercase().ends_with("_proxy")).collect();
    let child = {
        let stdout = std::fs::File::create(&stdout_path).unwrap();
        let stderr = std::fs::File::create(&stderr_path).unwrap();
        let mut command = Command::new(&daemon_exe_path);
        command.args(["--real", "--port", "0", "--state-dir"])
            .arg(&state)
            .env_clear().envs(env)
            .current_dir(&package)
            .stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
        TestChild(command.spawn().expect("real daemon must spawn"))
    };

    let endpoint_path = state.join("api-endpoint.json");
    let until = Instant::now() + Duration::from_secs(60);
    while !endpoint_path.exists() {
        assert!(Instant::now() < until, "daemon never published api-endpoint.json; stderr={}",
            std::fs::read_to_string(&stderr_path).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(300));
    }
    let endpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
    assert_eq!(endpoint["schema"], "api-endpoint/1");
    let api = endpoint["url"].as_str().expect("endpoint url").to_owned();

    let ctx = egui::Context::default();
    let mut app = desktop::Workbench::new_with_backend(ServiceOptions {
        mode: Mode::Real, state_dir: state.clone(), worker_exe: aw_cli.clone(),
        gateway_key: None, gateway_model_token: None, remote_sessions: None,
    }, Some(api), &ctx).expect("HTTP attach to real daemon");

    // 真实模式 + 本机连接设置为空 → 首启自动弹连接设置；遮挡层吞点击，先关。
    for _ in 0..3 { render(&mut app, &ctx); }
    if app.onboarding_form_open_for_test() {
        click_label(&mut app, &ctx, "关闭设置");
        for _ in 0..3 { render(&mut app, &ctx); }
    }

    // provision：与设置弹窗「自动准备并连接 Worker」同一命令路径（真实 SSH
    // 预检 + 资产安装，模型三元组随请求进 gateway）。
    app.send("worker-provision".into(), UiCommand::ProvisionWorker {
        request: ProvisionRequest {
            host: host.clone(), root_user, root_password: password.as_bytes().to_vec(),
            model_base_url: model_base_url.clone(), model_token: model_token.as_bytes().to_vec(),
            model: model_name.clone(),
        },
    });
    wait_until(&mut app, &ctx, &secrets, Instant::now() + Duration::from_secs(300),
        "worker preflight (gateway ready)", |snapshot| {
            snapshot.gateways.iter().any(|gateway| gateway.preflight_passed && gateway.credentials_available)
        }, |snapshot| {
            let mut failures = Vec::new();
            if let Some(ledger) = &snapshot.provision_ledger {
                if let Some(code) = &ledger.failure_code {
                    failures.push(format!("provisioning failed: {code}"));
                }
            }
            failures
        });

    // 项目工作流：建项目 → 导入定稿设计 → 确认 → 提交（真实模型执行）。
    // HTTP 合同（stage_import）：设计文档必须先落在 <state>/imports/ 下，
    // ProjectImport 的 path 是裸文件名（与 live8 同款；绝对路径会被拒收）。
    let imports_dir = state.join("imports");
    std::fs::create_dir_all(&imports_dir).unwrap();
    let design = "# 已定稿设计：库存查询 CLI\n\n## 目标\n实现一个命令行库存查询工具。\n\n\
        ## 范围\n1. 单文件 Rust 实现（inventory.rs）。\n2. 子命令 query <sku> 输出库存数量。\n\
        3. 内置 3 条示例库存记录。\n\n## 验收\n- inventory.rs 用 rustc 编译通过。\n\
        - query A001 的输出包含数量。\n- 不引入第三方依赖。\n";
    let document_name = "gui-e2e-design.md";
    std::fs::write(imports_dir.join(document_name), design).unwrap();
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "GUI real E2E".into() });
    wait_until(&mut app, &ctx, &secrets, Instant::now() + Duration::from_secs(60),
        "project created", |snapshot| snapshot.projects.len() == 1, |_| Vec::new());
    let project_id = app.snapshot().projects[0].id.clone();
    app.send("import".into(), UiCommand::ProjectImport { project_id: project_id.clone(), path: PathBuf::from(document_name) });
    wait_until(&mut app, &ctx, &secrets, Instant::now() + Duration::from_secs(60),
        "document imported", |snapshot| {
            snapshot.projects[0].document.as_ref().is_some_and(|doc| !doc.confirmed)
        }, |_| Vec::new());
    let (version, sha) = {
        let snapshot = app.snapshot();
        let doc = snapshot.projects[0].document.as_ref().unwrap();
        (doc.version, doc.sha256.clone())
    };
    app.send("confirm".into(), UiCommand::ProjectConfirm { project_id: project_id.clone(), version, sha256: sha.clone() });
    wait_until(&mut app, &ctx, &secrets, Instant::now() + Duration::from_secs(60),
        "document confirmed", |snapshot| {
            snapshot.projects[0].document.as_ref().is_some_and(|doc| doc.confirmed)
        }, |_| Vec::new());
    app.send("work-submit".into(), UiCommand::ProjectWorkSubmit { project_id: project_id.clone() });
    wait_until(&mut app, &ctx, &secrets, Instant::now() + Duration::from_secs(900),
        "project work done (real model on real worker)", |snapshot| {
            snapshot.runs.iter().any(|view| view.run.status == "done")
        }, |snapshot| {
            snapshot.runs.iter().filter_map(|view| {
                if matches!(view.run.status.as_str(), "failed" | "unknown" | "cancelled") {
                    Some(format!("run reached {} before done", view.run.status))
                } else { None }
            }).collect()
        });

    // 页面证据：项目页对 done 运行的可见文案。
    app.set_page_for_test(desktop::Page::Projects);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("任务：已完成"), "done run must be visible on the projects page: {text}");

    // 独立账本核验：不经 GUI/daemon 内存，直接读已准备 Worker 的 gateway
    // controller 账本（项目 work run 落在那里；projects 账本的 runs 表属于
    // legacy 引擎，direct 工作流不写它）。路径链与 service/ssh_manager 同源：
    // <state>/provisioning-ledger.json → gateway 配置 → controller 配置 →
    // controller_base/<state_dir>/controller.sqlite。
    let ledger_json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("provisioning-ledger.json"))
            .expect("provisioning-ledger.json must exist after provision")).unwrap();
    let gateway_path = PathBuf::from(ledger_json["gateway_path"].as_str()
        .expect("provision ledger must record gateway_path"));
    let gateway: serde_json::Value = serde_json::from_slice(&std::fs::read(&gateway_path)
        .expect("gateway config must exist")).unwrap();
    let controller_path = {
        let configured = PathBuf::from(gateway["controller_config"].as_str()
            .expect("gateway config must name its controller config"));
        if configured.is_absolute() { configured }
        else { gateway_path.parent().expect("gateway config parent").join(configured) }
    };
    let controller: serde_json::Value = serde_json::from_slice(&std::fs::read(&controller_path)
        .expect("controller config must exist")).unwrap();
    let database = controller_path.parent().expect("controller config parent")
        .join(controller["state_dir"].as_str().expect("controller state_dir"))
        .join("controller.sqlite");
    assert!(database.is_file(), "gateway controller ledger missing at {}", database.display());
    let connection = rusqlite::Connection::open_with_flags(&database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let bodies: Vec<String> = {
        let mut statement = connection.prepare("SELECT body FROM runs").unwrap();
        let rows = statement.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(|row| row.unwrap()).collect()
    };
    let work_runs: Vec<serde_json::Value> = bodies.iter().map(|body| {
        serde_json::from_str::<serde_json::Value>(body).unwrap()
    }).filter(|run| run["template"] == "project-work-v1"
        && run["detail"]["project_work"]["project_id"] == project_id.as_str()).collect();
    assert_eq!(work_runs.len(), 1, "exactly one project-work run expected, got {} (runs total {})",
        work_runs.len(), bodies.len());
    let run = &work_runs[0];
    assert_eq!(run["status"], "done");
    assert_eq!(run["detail"]["owner_admission"], "admitted");
    assert_eq!(run["detail"]["report"]["artifact"]["document_sha256"], sha, "artifact must bind the confirmed document");
    let artifact_dir = PathBuf::from(run["detail"]["artifact_dir"].as_str().unwrap());
    let artifacts_root = state.join("artifacts");
    assert!(artifact_dir.is_dir() && artifact_dir.starts_with(&artifacts_root),
        "artifact dir {} must live under {}", artifact_dir.display(), artifacts_root.display());
    let file_count = std::fs::read_dir(&artifact_dir).unwrap()
        .filter_map(|entry| entry.ok()).filter(|entry| entry.path().is_file()).count();
    assert!(file_count > 0, "artifact dir must not be empty");
    // 泄漏守卫最后一环：渲染文本之外，页面文本已知不含凭据（wait_until 全程
    // 断言）；这里只复述证据位置。
    println!("EVIDENCE gui_real_project_workflow done: run={} artifact_dir={} files={}",
        run["id"].as_str().unwrap_or("?"), artifact_dir.display(), file_count);
}
