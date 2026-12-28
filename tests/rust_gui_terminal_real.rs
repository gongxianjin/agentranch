#![cfg(feature = "gui")]
//! 终端支柱真机证据 + 用户缺陷复现（2026-12-28 用户手动实测报告：
//! 「远程会话连上了，但点远程终端没有反应」）。
//!
//! 门控：环境变量 `AGENTRANCH_REAL_WORKER_PASSWORD` 缺失/为空时干净跳过，
//! 不碰网络、不建 junction。密钥只经环境变量进内存，不进代码、不进日志；
//! 每轮轮询都断言渲染文本从不包含密码（泄漏守卫）。
//!
//! 正向 `real_remote_shell_loopback_evaluates_remote_marker`：
//! 1. junction 打包 `runtime/`+`tools/` 到测试 exe 旁 → `RemoteSessions::bundled()`
//!    解析到真实打包 Python+Paramiko（helper 缺失时会话启动即失败，测试可见红）。
//! 2. 复制包内 `tools/known_hosts`（含 172.28.8.221 ed25519 公钥）到 state_dir。
//! 3. 点主机行零表单直连真实 SSH（bash -l 交互 shell）。
//! 4. 键入 `echo AO-REAL-$((6*7))` + Enter。
//! 5. 断言渲染文本出现 `AO-REAL-42`——「42」只能来自远程 shell 求值，
//!    本地回显/伪回环不可能产生。
//! 负向 `wrong_password_must_fail_visibly`：错密码必须在 45s 内让会话可见地
//! 进入 failed/disconnected（防空洞绿；代价：目标 sshd 留一条失败认证记录）。

#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::config::Mode;
use eframe::egui;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const REAL_HOST: &str = "172.28.8.221";
const RUNTIME_DIR_ENV: &str = "AGENTRANCH_REAL_RUNTIME_DIR";
const DEFAULT_RUNTIME_DIR: &str = r"C:\ar-real-runtime\ar-0.4.1-release-1adda8d2beab061e";
const PASSWORD_ENV: &str = "AGENTRANCH_REAL_WORKER_PASSWORD";

fn workbench_viewport() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))
}

fn app(state: &Path) -> (desktop::Workbench, egui::Context) {
    let ctx = egui::Context::default();
    let app = desktop::Workbench::new(agentranch::core::service::ServiceOptions {
        mode: Mode::Local,
        state_dir: state.into(),
        worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(),
        gateway_key: None,
        gateway_model_token: None,
        remote_sessions: None,
    }, &ctx).unwrap();
    (app, ctx)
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

fn frame_with_events(app: &mut desktop::Workbench, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(workbench_viewport()), events, ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    output
}

fn click_at(app: &mut desktop::Workbench, ctx: &egui::Context, pos: egui::Pos2) {
    let mut last = frame_with_events(app, ctx, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        last = frame_with_events(app, ctx, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
        ]);
    }
    let _ = last;
}

fn click_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) {
    let output = render(app, ctx);
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label))
        .unwrap_or_else(|| panic!("missing clickable label {label}; rendered text: {}", rendered_text(&output)));
    click_at(app, ctx, pos);
}

fn type_line_and_enter(app: &mut desktop::Workbench, ctx: &egui::Context, line: &str) {
    let events = vec![
        egui::Event::Text(line.to_owned()),
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() },
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: false, repeat: false, modifiers: Default::default() },
    ];
    frame_with_events(app, ctx, events);
}

/// junction 打包 runtime/tools 到测试 exe 旁（bundled() 按 exe 目录解析）。
///
/// deps 目录是全部测试二进制共享的 exe 父目录，`rust_session_credentials`
/// 等测试会往这里写「synthetic interpreter marker」假 python.exe fixture——
/// 只检查存在性会把假 exe 当可用运行时（真实教训：spawn 报 os error 216
/// BAD_EXE_FORMAT）。清链接用 `rmdir`（对 junction 只删链接本身，绝不递归
/// 进目标目录），删完校验目标 python.exe 仍完好。
///
/// 实测 2026-12-28：两个真机测试在 cargo test 里并行线程跑，各自删/建同一
/// 组 junction 会互撞（A 的 mklink 撞 B 刚建的「已存在」；B 的 remove_dir_all
/// 撞 A 已删掉的 NotFound）。修法两层：健康链接直接跳过（无重建即无竞态；
/// 假 marker 44 字节撑不过 100KB 门槛，真目录会被重建覆盖），再以进程内互斥
/// 锁把重建段串行化。
static JUNCTION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// junction 健康判定：链接目标就是本轮 runtime 根（read_link 去掉 `\\?\` /
/// `\??\` 前缀后大小写不敏感比较），且探测文件经链接可达、尺寸合格。
fn junction_healthy(link: &Path, target: &Path, probe: &Path, min_size: u64) -> bool {
    fn normalized(path: &std::path::PathBuf) -> String {
        let raw = path.to_string_lossy();
        raw.trim_start_matches(r"\??\").trim_start_matches(r"\\?\").to_owned()
    }
    let points_at_target = std::fs::read_link(link)
        .map(|stored| normalized(&stored).eq_ignore_ascii_case(&normalized(&target.to_path_buf())))
        .unwrap_or(false);
    if !points_at_target { return false; }
    for _ in 0..3 {
        if std::fs::metadata(link.join(probe)).map(|m| m.is_file() && m.len() >= min_size).unwrap_or(false) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    false
}

fn ensure_runtime_junctions() {
    let _guard = JUNCTION_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let root = PathBuf::from(std::env::var(RUNTIME_DIR_ENV).unwrap_or_else(|_| DEFAULT_RUNTIME_DIR.into()));
    let real_python = root.join("runtime").join("python").join("python.exe");
    assert!(real_python.is_file() && real_python.metadata().map(|m| m.len() > 100_000).unwrap_or(false),
        "runtime source missing or marker-sized under {} (extract release zip there first)", root.display());
    for name in ["runtime", "tools"] {
        let link = exe_dir.join(name);
        let target = root.join(name);
        let (probe, min_size) = if name == "runtime" {
            (Path::new("python").join("python.exe"), 100_000)
        } else {
            (PathBuf::from("paramiko_session.py"), 1_000)
        };
        if junction_healthy(&link, &target, &probe, min_size) { continue; }
        let out = std::process::Command::new("cmd").args(["/C", "rmdir"])
            .arg(to_backslash(&link)).output().unwrap();
        if !out.status.success() && link.exists() {
            // 实测 2026-12-28：rmdir 报失败后链接可能已被并行方删掉（竞态），
            // 重查存在性挡掉；真删不动才 panic，并带出 rmdir 的 stderr 供诊断。
            if let Err(error) = std::fs::remove_dir_all(&link) {
                panic!("stale fixture dir must be removable ({}): rmdir stderr={:?} io={}",
                    link.display(), String::from_utf8_lossy(&out.stderr), error);
            }
        }
        assert!(real_python.is_file(), "junction removal must never touch the real runtime");
        let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J"])
            .arg(to_backslash(&link)).arg(to_backslash(&target)).output().unwrap();
        assert!(out.status.success(), "mklink /J {} failed: {} {}",
            name, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}

fn to_backslash(path: &Path) -> String {
    path.to_str().expect("non-utf8 path").replace('/', "\\")
}

fn real_password() -> Option<String> {
    std::env::var(PASSWORD_ENV).ok().filter(|value| !value.trim().is_empty())
}

fn poll_for(app: &mut desktop::Workbench, ctx: &egui::Context, password: &str,
            deadline: Instant, mut satisfied: impl FnMut(&str, &str) -> bool, what: &str) -> String {
    loop {
        let text = rendered_text(&render(app, ctx));
        assert!(!text.contains(password), "credential leak: password reached rendered UI");
        let screens = app.remote_screen_texts_for_test().join("\n===== tab =====\n");
        assert!(!screens.contains(password), "credential leak: password reached terminal screen");
        if satisfied(&text, &screens) {
            return screens;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for {what}; rail/rendered text:\n{text}\n===== terminal screens =====\n{screens}");
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// 正向：真实 SSH 远程 shell 回环——点主机行 → 远程 bash 求值算术标记 →
/// 渲染文本出现 AO-REAL-42。同时就是用户「连上了但终端没反应」的复现测试：
/// 输出路径断（超时且渲染文本无任何远程内容）或键入路径断（提示符在但无 42）
/// 都会在此可见红，panic 文本区分两者。
#[test]
fn real_remote_shell_loopback_evaluates_remote_marker() {
    let Some(password) = real_password() else {
        println!("SKIP {PASSWORD_ENV} not set; real-machine shell loopback not exercised");
        return;
    };
    ensure_runtime_junctions();
    let t = tempfile::tempdir().unwrap();
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    std::fs::copy(exe_dir.join("tools").join("known_hosts"), t.path().join("known_hosts"))
        .expect("packaged known_hosts must exist through tools junction");
    let (mut app, ctx) = app(t.path());
    app.set_configured_workers_for_test([REAL_HOST, "", "", ""], &password);
    app.set_page_for_test(desktop::Page::Terminal);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains(&format!("○ {REAL_HOST}")), "host row must render: {text}");

    click_label(&mut app, &ctx, &format!("○ {REAL_HOST}"));
    // 给 SSH 握手 + tmux/bash 启动留时间（LAN 2-5s；queued 阶段 send_input
    // 会丢字节，先等会话起来再键入）。
    std::thread::sleep(Duration::from_secs(8));
    render(&mut app, &ctx);

    // 轮询内反复 聚焦+键入：焦点时序（首帧点击可能落在会话起来之前）不再
    // 是单点故障；marker 只要有一轮落到 PTY 就会求值出现。
    let line = "echo AO-REAL-$((6*7))";
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut next_attempt = Instant::now();
    let screens;
    loop {
        let text = rendered_text(&render(&mut app, &ctx));
        assert!(!text.contains(&password), "credential leak: password reached rendered UI");
        let current = app.remote_screen_texts_for_test().join("\n===== tab =====\n");
        assert!(!current.contains(&password), "credential leak: password reached terminal screen");
        if current.contains("AO-REAL-42") {
            screens = current;
            break;
        }
        if Instant::now() > deadline {
            panic!("timeout waiting for AO-REAL-42; focused widget: {:?}; rail:\n{text}\n===== terminal screens =====\n{current}",
                ctx.memory(|memory| memory.focused()));
        }
        if Instant::now() >= next_attempt {
            // 中央终端区聚焦（egui_xterm 须点击网格内部才拿键盘焦点）再键入。
            click_at(&mut app, &ctx, egui::pos2(700., 600.));
            type_line_and_enter(&mut app, &ctx, line);
            next_attempt = Instant::now() + Duration::from_secs(6);
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    assert!(screens.contains("AO-REAL-42"), "remote shell must evaluate the arithmetic marker: {screens}");
}

/// 负向：错密码必须可见失败（failed/disconnected 会话 chip），证明正向断言
/// 不是无差别绿。代价：目标 sshd 留一条失败认证记录。
#[test]
fn wrong_password_must_fail_visibly() {
    let Some(password) = real_password() else {
        println!("SKIP {PASSWORD_ENV} not set; negative path not exercised");
        return;
    };
    ensure_runtime_junctions();
    let t = tempfile::tempdir().unwrap();
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    std::fs::copy(exe_dir.join("tools").join("known_hosts"), t.path().join("known_hosts")).unwrap();
    let (mut app, ctx) = app(t.path());
    app.set_configured_workers_for_test([REAL_HOST, "", "", ""], &format!("{password}-WRONG"));
    app.set_page_for_test(desktop::Page::Terminal);
    click_label(&mut app, &ctx, &format!("○ {REAL_HOST}"));

    let deadline = Instant::now() + Duration::from_secs(45);
    poll_for(&mut app, &ctx, &password, deadline,
        |text, _screens| text.contains("disconnected") || text.contains("failed"),
        "visible session failure with wrong password");
}
