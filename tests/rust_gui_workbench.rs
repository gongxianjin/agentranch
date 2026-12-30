#![cfg(feature = "gui")]
#[path = "../src/desktop/mod.rs"]
mod desktop;
use agentranch::{config::Mode, core::service::{ServiceOptions, Readiness, UiCommand}};
use eframe::egui;
use std::{path::Path, time::{Duration, Instant}};

fn workbench_viewport() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))
}

fn app(state: &Path, mode: Mode) -> (desktop::Workbench, egui::Context) {
    let ctx = egui::Context::default();
    // 图标化 rail（2026-12-29）的悬停提示测试：egui tooltip 有真实时间门槛
    //（静止 delay/点击后 0.1s 抑制/同层「第一个赢」要等旧的自己关），headless
    // 连帧全部过不了。用 egui 的调试开关让所有悬停提示无条件渲染（生产不变）。
    ctx.memory_mut(|mem| mem.set_everything_is_visible(true));
    let app = desktop::Workbench::new(ServiceOptions { mode, state_dir: state.into(), worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(), gateway_key: None, gateway_model_token: None, remote_sessions: None }, &ctx).unwrap();
    (app, ctx)
}
fn wait(app: &mut desktop::Workbench, predicate: impl Fn(&agentranch::core::service::AppSnapshot) -> bool) {
    let until = Instant::now() + Duration::from_secs(12);
    while Instant::now() < until {
        app.poll();
        if predicate(&app.snapshot()) && app.pending_count() == 0 { return; }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("workbench did not converge: {:?}", app.snapshot());
}
fn render(app: &mut desktop::Workbench, ctx: &egui::Context) -> egui::FullOutput {
    // 1100x1200 keeps the document preview inside the detail scroll's visible
    // region; at smaller heights the taller productized labels push it below
    // the fold and egui culls the etched text from the headless output.
    let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(workbench_viewport()), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    // A headless renderer intentionally does not upload GPU textures.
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

fn scroll_project_detail(app: &mut desktop::Workbench, ctx: &egui::Context, delta: f32) -> egui::FullOutput {
    let viewport = workbench_viewport();
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(viewport),
        events: vec![
            egui::Event::PointerMoved(egui::pos2(1050., 1100.)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0., delta),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Default::default(),
            },
        ],
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    output.textures_delta.clear();
    output
}

fn seek_text(app: &mut desktop::Workbench, ctx: &egui::Context, needle: &str) -> egui::FullOutput {
    // Egui clamps the first real wheel event at the scroll limit. From the
    // bottom, bounded upward steps visit every document-card anchor without
    // inflating the window or relying on culled shapes from a prior viewport.
    scroll_project_detail(app, ctx, 10_000.);
    for _ in 0..40 {
        let output = render(app, ctx);
        if rendered_text(&output).contains(needle) { return output; }
        scroll_project_detail(app, ctx, -200.);
    }
    panic!("GUI text not reachable after bounded scrolling: {needle}");
}
// 用户裁定 2026-12-28（下午）：终端页像 Windows Terminal——「＋」图标直接
// 开本地 shell；「☁」零表单直连 Worker（2026-12-29 图标化 rail）。旧
// 「新建远程会话」表单删除。（remote-only 裁定仍约束项目/作业编排。）
#[test]
fn terminal_page_offers_instant_local_tabs_and_zero_form_remote() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("＋"), "instant local terminal entry must be offered: {text}");
    assert!(text.contains("☁"), "zero-form remote terminal entry must be offered: {text}");
    assert!(!text.contains("新建远程会话"), "the creation form must be gone: {text}");
}

// 用户需求 2026-12-28：一键隐藏顶栏 + 左侧终端 rail（沉浸模式），只留终端
// 内容。恢复控件必须保持鼠标可达——终端吃键盘焦点，快捷键不可靠。
#[test]
fn immersive_mode_hides_toolbar_and_rail_until_restore_is_clicked() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("agentranch"), "toolbar starts visible: {text}");
    assert!(left_strip_texts(&render(&mut app, &ctx)).iter().any(|t| t == "☁"), "terminal rail starts visible (icon in left strip): {text}");
    // 用户裁定 2026-12-29：底部「节点与依赖」状态条从普通页面全部移除，
    // 完整面板只在诊断模式（strip 不存在，就不存在「沉浸要不要藏它」）。
    assert!(!text.contains("节点与依赖"), "dependency status strip is gone from normal pages: {text}");

    click_label(&mut app, &ctx, "沉浸");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(!text.contains("agentranch"), "toolbar must hide in immersive mode: {text}");
    assert!(!left_strip_texts(&render(&mut app, &ctx)).iter().any(|t| t == "☁"), "terminal rail must hide in immersive mode: {text}");
    assert!(text.contains("显示界面"), "a mouse-reachable restore control must remain: {text}");

    click_label(&mut app, &ctx, "显示界面");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("agentranch"), "toolbar must come back after restore: {text}");
    assert!(left_strip_texts(&render(&mut app, &ctx)).iter().any(|t| t == "☁"), "rail must come back after restore: {text}");
}

// 用户 bug 实测 2026-12-29：开着终端进沉浸，终端 widget 不能被顶部的恢复条
// 挤成窗口底部一条细缝（egui with_layout(Align::Center) 会吞掉剩余全部高度），
// 终端字形网格必须仍然覆盖中央区。
#[test]
fn immersive_mode_with_active_terminal_keeps_terminal_mesh_covering_central_area() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "＋");
    // 等终端 widget 完成首帧布局（字形/背景网格以 Mesh 绘制，无需等 PTY 出字）。
    let mut mesh_ready = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let out = render(&mut app, &ctx);
        let (verts, bbox) = mesh_summary(&out);
        if verts > 50 && bbox.as_ref().is_some_and(|r| r.height() > 300.0) { mesh_ready = true; break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(mesh_ready, "non-immersive local terminal must paint a large mesh before immersive mode");
    click_label(&mut app, &ctx, "沉浸");
    let after = render(&mut app, &ctx);
    let (verts, bbox) = mesh_summary(&after);
    let bbox = bbox.expect("terminal mesh must still exist in immersive mode");
    assert!(verts > 50, "terminal mesh must keep its glyphs/background in immersive mode, got {verts} verts");
    assert!(
        bbox.top() < 300.0 && bbox.height() > 300.0,
        "terminal mesh must cover the central area below the restore strip, got bbox {bbox:?}"
    );
}

/// 左条带（rail 宽 48px）里画出的文本。rail 图标化后「☁/＋/>_」既出现在
/// rail 图标里也出现在中央空态指引文字里；只有左条带坐标才能独证 rail 本体
/// 的显隐（沉浸测试用）。
fn left_strip_texts(output: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            // 左栏宽 220（2026-12-29 第二轮：Termius 竖排会话条）。
            egui::epaint::Shape::Text(t) if t.pos.x < 220. => out.push(t.galley.job.text.clone()),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    output.shapes.iter().for_each(|c| walk(&c.shape, &mut out));
    out
}

fn mesh_summary(output: &egui::FullOutput) -> (usize, Option<egui::Rect>) {
    use egui::epaint::Shape;
    let mut verts = 0usize;
    let mut bbox: Option<egui::Rect> = None;
    for clipped_shape in &output.shapes {
        if let Shape::Mesh(m) = &clipped_shape.shape {
            verts += m.vertices.len();
            let r = m.calc_bounds();
            bbox = Some(match bbox { None => r, Some(a) => a.union(r) });
        }
    }
    (verts, bbox)
}

// 用户 bug 实测 2026-12-29：沉浸模式只应隐藏顶栏和左栏，不能连「没有终端
// 可看」的指引一起吞掉——无活动 tab 时中央区不能是一块全黑。
#[test]
// 左栏（2026-12-29 第二轮按用户截图）：会话/主机行显示完整 IP（色点+全文），
// 动作按钮（＋/☁）保持纯图标，解释性文字删除；动作说明悬停即显。
#[test]
fn terminal_rail_rows_show_full_host_text_and_actions_stay_icon_only() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(!text.contains("共用同一渲染器"), "rail must drop engineering narration: {text}");
    assert!(!text.contains("＋ 新建终端"), "rail actions must be icon-only: {text}");
    assert!(!text.contains("在 Worker 上打开"), "rail must drop remote narration: {text}");
    assert!(text.contains("☁"), "remote action must be a cloud icon: {text}");
    hover_label(&mut app, &ctx, "☁");
    let text = rendered_text(&render(&mut app, &ctx));
    // 断言词取 tooltip 独有片段（空态指引里也有「新建远程终端」，避免空断言）。
    assert!(text.contains("连接第一个可用 Worker"), "hovering the cloud icon must reveal its purpose: {text}");
    hover_label(&mut app, &ctx, "＋");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("打开本地 shell）"), "hovering the plus icon must reveal its purpose: {text}");
}

// 会话行（本地 `>_ 本地 1`，远程 `● 完整IP`）右端常驻 ✕：点 ✕ 关会话。
#[test]
fn rail_session_rows_close_via_their_x() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "＋");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains(">_ 本地 1"), "local session must appear as a full-text row: {text}");
    hover_label(&mut app, &ctx, ">_ 本地 1");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("✕"), "the close affordance must render alongside the row: {text}");
    click_label(&mut app, &ctx, "✕");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(!text.contains(">_"), "clicking ✕ must close the session: {text}");
}

#[test]
fn immersive_mode_without_open_terminal_still_shows_guidance() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "沉浸");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("显示界面"), "restore control stays reachable: {text}");
    assert!(text.contains("没有打开的终端"), "immersive mode with no terminal must still guide the user instead of a black pane: {text}");
}

// 四页 IA：默认启动落在终端页（日常主入口）；项目工作流仍是设计文档驱动，
// 不得退回固定样例任务派发。
#[test]
fn default_workbench_starts_on_terminal_and_projects_stay_design_led_not_sample_dispatch() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(left_strip_texts(&render(&mut app, &ctx)).iter().any(|t| t == "☁"), "startup must land on the terminal page (icon rail): {text}");
    assert!(!text.contains("sum-native-v1"), "fixed diagnostic template must not be the primary workflow");
    app.set_page_for_test(desktop::Page::Projects);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("新建项目"), "project creation entry missing: {text}");
    assert!(text.contains("定稿设计文档"), "document-led entry missing: {text}");
    assert!(!text.contains("sum-native-v1"), "fixed diagnostic template must not be the primary workflow");
}
/// 按 galley 全文精确匹配收集文本 shape（跨 Shape::Vec 递归）。
/// 用于区分同前缀文本（如页签「3 提交项目」与 section 标题「提交项目」）。
fn find_text_shapes(output: &egui::FullOutput, needle: &str) -> Vec<egui::epaint::TextShape> {
    fn walk<'a>(shape: &'a egui::epaint::Shape, needle: &str, out: &mut Vec<&'a egui::epaint::TextShape>) {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.job.text == needle => out.push(t),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, needle, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    output.shapes.iter().for_each(|c| walk(&c.shape, needle, &mut out));
    out.into_iter().map(|t| t.clone()).collect()
}

/// 项目左栏简化（用户反馈 2026-12-29）：①左栏删「技能/会话」按钮——顶栏已直达
/// 这两页，左栏按钮是重复入口（take_skills_toggle/take_sessions_toggle 机制保留）；
/// ②导航与新项目入口图标化：⌂ 工作台 / ▦ 项目 / ✚ 新建（hover 显「新建项目」），
/// 「项目名称」文字 label 收进输入框 hint_text；③项目行单行化：「● 名称」+
/// hover tooltip 显阶段摘要（galley 单行不换行）。侧栏文本按位置过滤：
/// 项目左栏 default_size 255，且排除顶部工具条（y ≤ 48）的页签。
fn project_sidebar_texts(output: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) if t.pos.x < 255. && t.pos.y > 48. => out.push(t.galley.job.text.clone()),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    output.shapes.iter().for_each(|c| walk(&c.shape, &mut out));
    out
}

#[test]
fn project_sidebar_icons_drops_duplicate_entries_and_one_line_rows() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "左栏项目".into() });
    wait(&mut app, |s| s.projects.len() == 1);
    go_to_projects(&mut app, &ctx);
    let output = render(&mut app, &ctx);
    let sidebar = project_sidebar_texts(&output);
    assert!(!sidebar.iter().any(|t| t.contains("技能")), "sidebar must drop the skills button (toolbar is the single entry): {sidebar:?}");
    assert!(!sidebar.iter().any(|t| t.contains("会话")), "sidebar must drop the sessions button: {sidebar:?}");
    assert!(sidebar.iter().any(|t| t == "⌂ 工作台"), "nav must be house icon + label: {sidebar:?}");
    assert!(sidebar.iter().any(|t| t == "▦ 项目"), "nav must be grid icon + label: {sidebar:?}");
    // 新建入口是 painter 画的加号图标（egui 默认字体缺 ✚ 字形，真机渲染成空白
    // ——2026-12-29 用户反馈），不再是文本按钮：侧栏不得出现 "✚" 文本形状。
    assert!(sidebar.iter().all(|t| t != "✚"), "creation entry must be a painted icon, not a text glyph: {sidebar:?}");
    // ＋新建 与 删除 两个图标都在左栏注册固定 id 的可点击 response。
    let plus_rect = ctx.read_response(egui::Id::new("project-create-icon")).expect("plus icon must register its response").rect;
    assert!(plus_rect.left() < 255., "plus icon must live in the sidebar: {plus_rect:?}");
    let trash_rect = ctx.read_response(egui::Id::new("project-delete-icon")).expect("delete icon must register its response").rect;
    assert!(trash_rect.left() < 255., "delete icon must live in the sidebar: {trash_rect:?}");
    // 加号由 ≥2 条线段画成（横+竖）：遍历形状找穿过加号矩形的 Line。
    fn strokes_through(shape: &egui::epaint::Shape, rect: egui::Rect) -> usize {
        match shape {
            egui::epaint::Shape::LineSegment { points, .. } => usize::from(points.iter().any(|p| rect.contains(*p))),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().map(|s| strokes_through(s, rect)).sum(),
            _ => 0,
        }
    }
    let strokes = output.shapes.iter().map(|c| strokes_through(&c.shape, plus_rect)).sum::<usize>();
    assert!(strokes >= 2, "plus icon must be painted with at least two strokes: {strokes}");
    // 左栏宽度必须逐帧稳定：图标行预留宽度不足会溢出，egui 0.37 面板把扩大的
    // outer_rect 存回状态 → 每帧涨 14px（2026-12-29 真实回归，修于 reserve 72）。
    for _ in 0..3 {
        let _ = render(&mut app, &ctx);
        let plus_now = ctx.read_response(egui::Id::new("project-create-icon")).expect("plus icon must keep rendering").rect;
        assert_eq!(plus_now, plus_rect, "sidebar width must not drift between frames (panel size feedback loop): {plus_rect:?} -> {plus_now:?}");
    }
    // 「新建项目」只能是图标的 hover tooltip，不得再是文字按钮：everything_is_visible
    // 下 tooltip 无条件渲染，tooltip 字号必须精确等于 theme Body（苹果排版后 Body=15，
    // 与 action 按钮显式 15 同值——「不是按钮」的结构证明由上方 ≥2 笔画图标钉承担，
    // 这里钉 tooltip 跟随主题排版而非写死字号）。
    let body_size = ctx.style_of(egui::Theme::Dark).text_styles[&egui::TextStyle::Body].size;
    for shape in find_text_shapes(&output, "新建项目") {
        let size = shape.galley.job.sections.first().map(|s| s.format.font_id.size).unwrap_or_default();
        assert_eq!(size, body_size, "「新建项目」must be the icon tooltip tracking theme Body, not a standalone button style: size={size} body={body_size}");
    }
    let row = output.shapes.iter().find_map(|c| {
        fn find(shape: &egui::epaint::Shape) -> Option<egui::epaint::TextShape> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text.contains("左栏项目") => Some(t.clone()),
                egui::epaint::Shape::Vec(v) => v.iter().find_map(find),
                _ => None,
            }
        }
        find(&c.shape)
    }).expect("project row must render");
    assert_eq!(row.galley.rows.len(), 1, "project row must be single-line; details move to hover tooltip");
    let tip = hover_label(&mut app, &ctx, "● 左栏项目");
    let tip_text = rendered_text(&tip);
    assert!(tip_text.contains("文档待确认") || tip_text.contains("等待导入设计文档") || tip_text.contains("文档已确认"), "hovering the row must show the phase summary: {tip_text}");
}

/// 项目页翻页向导（用户反馈 2026-12-29③）：右侧从一整页长滚动改为 4 页翻页——
/// 「1 定稿设计 / 2 文件清单 / 3 提交项目 / 4 结果」；导航条（上一步/下一步/页签）
/// 固定在滚动区外底部；新项目初始页 = 1 定稿设计；非当前页的 section 不渲染。
#[test]
fn novice_detail_becomes_a_four_page_wizard_with_bottom_nav() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "向导项目".into() });
    wait(&mut app, |s| s.projects.len() == 1);
    go_to_projects(&mut app, &ctx);
    let output = render(&mut app, &ctx);
    let text = rendered_text(&output);
    // 四个页签 + 翻页按钮都要在（导航条固定底部，不随内容滚动）。
    for tab in ["1 定稿设计", "2 文件清单", "3 提交项目", "4 结果"] {
        assert!(text.contains(tab), "wizard tab missing: {tab} in {text}");
    }
    assert!(find_text_shapes(&output, "‹ 上一步").is_empty() == false || text.contains("‹ 上一步"), "prev button missing: {text}");
    assert!(text.contains("下一步 ›"), "next button missing: {text}");
    // 新项目初始页 = 1 定稿设计：本页 section 渲染、其余页 section 不渲染。
    assert!(!find_text_shapes(&output, "定稿设计").is_empty(), "page 1 must render the design section: {text}");
    assert!(find_text_shapes(&output, "产物").is_empty(), "artifacts section must stay on page 4, not page 1: {text}");
    assert!(!text.contains("完成 Worker 准备并确认上传版本后，才能提交项目"), "page 3 guidance must not render on page 1: {text}");
    // 下一步 → 页 2 文件清单：新项目尚未确认文档，页 2 显示引导而非清单编辑器。
    click_label(&mut app, &ctx, "下一步 ›");
    let page2 = rendered_text(&render(&mut app, &ctx));
    assert!(page2.contains("先确认设计文档"), "page 2 must guide unconfirmed projects: {page2}");
    // 再下一步 → 页 3 提交项目。
    click_label(&mut app, &ctx, "下一步 ›");
    let page3 = rendered_text(&render(&mut app, &ctx));
    assert!(page3.contains("才能提交项目"), "page 3 must show submit guidance: {page3}");
    // 再下一步 → 页 4 结果：产物 section 出现。
    click_label(&mut app, &ctx, "下一步 ›");
    let page4 = rendered_text(&render(&mut app, &ctx));
    assert!(!find_text_shapes(&render(&mut app, &ctx), "产物").is_empty(), "page 4 must show artifacts: {page4}");
    let _ = page4;
}

// 苹果式布局对称钉扎（2026-12-30 用户反馈「整个页面看起来不对称」）：
// 向导导航条（上一步/页签/下一步）与页面内容列都应在中央面板水平居中——
// 行左缘到面板左缘的距离 ≈ 面板右缘到行右缘的距离。中央面板背景是输出里
// 高度最大的填充矩形（顶栏/左栏都更矮，卡片在面板内不高于面板）。
fn tallest_painted_rect(output: &egui::FullOutput) -> egui::Rect {
    fn walk(shape: &egui::epaint::Shape, best: &mut Option<egui::Rect>) {
        match shape {
            egui::epaint::Shape::Rect(r) if r.fill != egui::epaint::Color32::TRANSPARENT
                // 中央面板背景：500 ≤ 宽 < 1100 排除顶栏与全屏底色（宽恰 1100）、
                // 左栏（254 宽）；全场只有中央面板同时够宽够高。
                && r.rect.width() >= 500. && r.rect.width() < 1100. => {
                if best.map_or(true, |b| r.rect.height() > b.height()) { *best = Some(r.rect); }
            }
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, best)),
            _ => {}
        }
    }
    let mut best: Option<egui::Rect> = None;
    output.shapes.iter().for_each(|c| walk(&c.shape, &mut best));
    best.expect("central panel background must be the tallest painted rect")
}

#[test]
fn wizard_nav_and_content_column_are_centered_in_the_panel() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "居中项目".into() });
    wait(&mut app, |s| s.projects.len() == 1);
    go_to_projects(&mut app, &ctx);
    let output = render(&mut app, &ctx);
    let panel = tallest_painted_rect(&output);
    // 对称性用文本矩形证明（按钮 padding 左右同值，结论同构）；文本精确匹配
    // 避免把 section 标题等撞进来。
    let nav = |needle: &str| {
        find_text_shapes(&output, needle).first().map(|t| {
            egui::Rect::from_min_size(t.pos, t.galley.size())
        }).unwrap_or_else(|| panic!("wizard nav text missing: {needle}"))
    };
    let prev = nav("‹ 上一步");
    let next = nav("下一步 ›");
    let left_gap = prev.left() - panel.left();
    let right_gap = panel.right() - next.right();
    assert!((left_gap - right_gap).abs() <= 8., "wizard nav row must be centered in the panel: left_gap={left_gap} right_gap={right_gap} panel={panel:?} prev={prev:?} next={next:?}");
    // 内容列：定稿设计页的路径输入是全宽子控件，其左右留白与列对称同构；
    // 且列有上限（苹果签名式窄内容列 ~760），不铺满整个面板。
    let input = ctx.read_response(egui::Id::new("doc-path-input")).expect("design page path input must render").rect;
    let input_left_gap = input.left() - panel.left();
    let input_right_gap = panel.right() - input.right();
    assert!((input_left_gap - input_right_gap).abs() <= 8., "content column must be centered: left={input_left_gap} right={input_right_gap} input={input:?}");
    assert!(input.width() <= 760., "content column must stay a capped Apple-style column: width={}", input.width());
}

// 苹果式图标化（2026-12-30 用户反馈②「可以用图标尽量用图标…需要很多文字的
// 都通过鼠标放在上面才展示」+ 澄清答复「主按钮留字，次要纯图标」）：
// novice 视图的次要动作改 26×26 画笔图标，完整含义进悬停文本；主按钮留字。
// 结构钉：图标盒 response ≤30px 见方——文本 Button（padding 9×2 + 字高 15）
// 装不进这个尺寸，有且仅有图标才注册得出这样的矩形。
#[test]
fn novice_header_and_pick_actions_become_icons_with_hover_explanations() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "图标项目".into() });
    wait(&mut app, |s| s.projects.len() == 1);
    go_to_projects(&mut app, &ctx);
    let output = render(&mut app, &ctx);
    for (id, hover) in [("back-to-home-icon", "返回工作台"), ("pick-document-icon", "选择设计文件…")] {
        let rect = ctx.read_response(egui::Id::new(id)).unwrap_or_else(|| panic!("{hover} icon must register {id}")).rect;
        assert!(rect.width() <= 30. && rect.height() <= 30., "{hover} must be an icon box, not a text button: {rect:?}");
    }
    let text = rendered_text(&output);
    assert!(text.contains("返回工作台"), "back icon must explain itself on hover: {text}");
    assert!(text.contains("选择设计文件…"), "pick icon must explain itself on hover: {text}");
    assert!(!find_text_shapes(&output, "导入设计文档").is_empty(), "the primary import action keeps its label");
}

// 恢复区的图标化与文案精简：刷新/重试改画笔图标（悬停给完整含义），
// 「放弃任务并释放名额」精简为「放弃任务」+悬停细节；三句常驻说明文字收进悬停。
// 恢复区对单个 run 在重试与放弃间互斥，所以分两个快照场景各测一侧。
#[test]
fn novice_recovery_actions_become_icons_and_copy_trims() {
    let ctx = egui::Context::default();
    // 悬停提示断言需要无条件渲染 tooltip（b6_app 不带这个调试开关）。
    ctx.memory_mut(|mem| mem.set_everything_is_visible(true));
    let mut app = b6_app(&ctx);
    // 场景 A：名额被未知任务占住（can_abandon）+ 本机受管目录缺失（刷新图标）。
    let mut state = b6_snapshot(vec![]);
    let mut project = b6_project("icon-project", "图标项目", None, false);
    project.project_path.clear();
    state.projects.push(project);
    let mut run = b6_run("icon-project", "unknown");
    run.can_abandon = true;
    state.runs.push(run);
    go_to_projects(&mut app, &ctx);
    app.set_snapshot_for_test(state);
    // Real 模式空 base_url 会在启动时自动弹连接设置，遮挡层吞 chips 点击，先关。
    click_label(&mut app, &ctx, "关闭设置");
    // 已有 run → 向导初始页 = 4 结果；切到页 3 提交项目看任务恢复/项目目录区。
    click_label(&mut app, &ctx, "3 提交项目");
    let output = render(&mut app, &ctx);
    let refresh = ctx.read_response(egui::Id::new("refresh-project-icon")).expect("refresh icon must register").rect;
    assert!(refresh.width() <= 30. && refresh.height() <= 30., "refresh must be an icon box, not a text button: {refresh:?}");
    // tooltip 只在 pointer 事件帧渲染（headless RawInput 无 pointer 时 egui 不画），
    // 所以把指针移到图标上再取一帧；everything_is_visible 下该帧 dump 含全部悬停文本。
    let text = rendered_text(&hover_frame(&mut app, &ctx, refresh.center()));
    assert!(text.contains("准备并校验本机受管目录"), "refresh icon must explain on hover: {text}");
    assert!(text.contains("释放名额"), "abandon button must keep its confirmation detail on hover: {text}");
    // 常驻长句收进悬停后，页面默认文本里不再出现。
    assert!(!text.contains("旧项目缺受管目录"), "directory narration must live in the hover, not the page: {text}");
    assert!(!text.contains("放弃任务并释放名额"), "abandon label must trim to 放弃任务: {text}");

    // 场景 B：失败但有精确退出证据（can_retry）→ 重试图标，解释收悬停。
    let mut retried = b6_snapshot(vec![]);
    let mut retried_project = b6_project("icon-project", "图标项目", None, false);
    retried_project.project_path.clear();
    retried.projects.push(retried_project);
    let mut failed = b6_run("icon-project", "failed");
    failed.can_retry = true;
    retried.runs.push(failed);
    app.set_snapshot_for_test(retried);
    let _ = render(&mut app, &ctx);
    let retry = ctx.read_response(egui::Id::new("retry-project-icon")).expect("retry icon must register").rect;
    assert!(retry.width() <= 30. && retry.height() <= 30., "retry must be an icon box, not a text button: {retry:?}");
    let retried_text = rendered_text(&hover_frame(&mut app, &ctx, retry.center()));
    assert!(retried_text.contains("不重放旧结果"), "retry icon must explain on hover: {retried_text}");
    assert!(!retried_text.contains("已有精确退出证据"), "retry narration must live in the hover, not the page: {retried_text}");
}

/// 把指针停在 `pos` 上渲染一帧并返回输出（悬停提示断言用）。
fn hover_frame(app: &mut desktop::Workbench, ctx: &egui::Context, pos: egui::Pos2) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(workbench_viewport()),
        events: vec![egui::Event::PointerMoved(pos)],
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    output.textures_delta.clear();
    output
}

/// 四页 IA：启动落在终端页；断言项目工作流内容的测试先切到“项目”页。
fn go_to_projects(app: &mut desktop::Workbench, ctx: &egui::Context) {
    app.set_page_for_test(desktop::Page::Projects);
    let _ = render(app, ctx);
}
fn dismiss_first_launch_settings(app: &mut desktop::Workbench, ctx: &egui::Context) {
    // 真实模式 + 空 model base_url 会在启动时自动打开连接设置弹窗；其遮挡层
    // 会吞掉工具栏点击，需要先关掉。Modal 首帧只注册不绘制，先暖帧再点。
    if !app.onboarding_form_open_for_test() { return; }
    for _ in 0..3 { render(app, ctx); }
    click_label(app, ctx, "关闭设置");
    for _ in 0..3 { render(app, ctx); }
}

/// 悬停模拟（图标化 rail 用户需求 2026-12-29：文字补充悬停即显）。
/// 只移动指针不按键，随后的 render 输出里应出现 tooltip 文本。
fn hover_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::FullOutput {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label)).unwrap_or_else(|| panic!("missing hoverable label {label}; rendered text: {}", rendered_text(&output)));
    let viewport = workbench_viewport();
    let mut out = ctx.run_ui(egui::RawInput {
        screen_rect: Some(viewport),
        events: vec![egui::Event::PointerMoved(pos)],
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    out.textures_delta.clear();
    out
}

fn click_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::FullOutput {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label)).unwrap_or_else(|| panic!("missing clickable label {label}; rendered text: {}", rendered_text(&output)));
    let viewport = workbench_viewport();
    let mut last = output;
    for pressed in [true, false] {
        last = ctx.run_ui(egui::RawInput {
            screen_rect: Some(viewport),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        last.textures_delta.clear();
    }
    last
}

fn expand_project_directories(app: &mut desktop::Workbench, ctx: &egui::Context) {
    // Advanced project diagnostics is a deliberate two-step navigation; prove
    // both user-facing pointer clicks instead of setting an internal seam.
    // Ordinary workflow must not paint the retained engineering controls.
    ctx.style_mut_of(egui::Theme::Light, |style| style.animation_time = 0.0);
    // First real-mode launch opens the settings modal by design; dismiss it so
    // the workflow navigation underneath is reachable. The modal needs a
    // settling pass before its footer renders in headless output.
    if app.onboarding_form_open_for_test() {
        render(app, ctx);
        click_label(app, ctx, "关闭设置");
        render(app, ctx);
    }
    let ordinary = render(app, ctx);
    let ordinary_text = rendered_text(&ordinary);
    assert!(!ordinary_text.contains("项目与产物目录"), "ordinary workflow exposed project paths: {ordinary_text}");
    assert!(!ordinary_text.contains("执行依赖配置"), "ordinary workflow exposed config controls: {ordinary_text}");
    // The diagnostics entry lives at the 待办 page bottom since the four-page IA.
    app.set_page_for_test(desktop::Page::Todo);
    render(app, ctx);
    click_label(app, ctx, "高级 · 本地诊断");
    click_label(app, ctx, "项目诊断");
    let output = render(app, ctx);
    fn directory_center(shape: &egui::epaint::Shape) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == "项目与产物目录" => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(directory_center),
            _ => None,
        }
    }
    let pos = output.shapes.iter().find_map(|s| directory_center(&s.shape)).expect("project directory disclosure must render in project diagnostics tab");
    let viewport = workbench_viewport();
    for pressed in [true, false] {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(viewport),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
    }
}
// Omitting either core path, or substituting a guessed UI path, must fail.
// The actual empty directory and idle project must not become execution evidence.
#[test]
fn project_managed_paths_render_actual_core_locations_without_starting_work() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("create".into(), UiCommand::ProjectCreate { name: "目录展示".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let snapshot = app.snapshot();
    let project = &snapshot.projects[0];
    assert!(Path::new(&project.project_path).is_dir());
    assert!(Path::new(&project.product_path).is_dir());
    assert_eq!(std::fs::read_dir(&project.product_path).unwrap().count(), 0);
    expand_project_directories(&mut app, &ctx);
    let output = seek_text(&mut app, &ctx, "项目目录：");
    let text = rendered_text(&output);
    assert!(text.contains(&format!("项目目录：{}", project.project_path)), "actual project path missing: {text}");
    assert!(text.contains(&format!("产物目录：{}", project.product_path)), "actual product path missing: {text}");
    assert_eq!(app.snapshot().projects[0].phase, "needs_document");
    assert!(app.snapshot().projects[0].actions.is_empty());
    assert!(app.snapshot().runs.is_empty());
}
// A persisted pre-path record must stay unprepared during rendering; only the
// actual refresh widget may ask core to prepare and return managed locations.
#[test]
fn project_legacy_paths_stay_unprepared_until_explicit_refresh_click() {
    use agentranch::core::projects::Projects;
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    drop(Projects::open(&state).unwrap());
    let id = "760827c4-4d4d-4826-b06d-5b3e7d7a9292";
    let legacy = serde_json::json!({
        "id": id, "name": "旧项目", "phase": "needs_document",
        "document": null, "tasks": [], "actions": [], "blockers": [],
        "can_confirm": false, "can_split": false, "can_start": false,
        "can_test": false, "can_repair": false, "can_accept": false
    });
    let db = rusqlite::Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    db.execute("INSERT INTO projects(id,body) VALUES(?1,?2)", rusqlite::params![id, legacy.to_string()]).unwrap();
    drop(db);
    let (mut app, ctx) = app(&state, Mode::Real);
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    assert!(app.snapshot().projects[0].project_path.is_empty());
    assert!(app.snapshot().projects[0].product_path.is_empty());
    expand_project_directories(&mut app, &ctx);
    let output = seek_text(&mut app, &ctx, "项目目录：");
    let text = rendered_text(&output);
    assert!(!state.join("projects").exists(), "snapshot/render must not prepare directories");
    assert!(text.contains("项目目录：尚未准备目录"), "legacy project placeholder missing: {text}");
    assert!(text.contains("产物目录：尚未准备目录"), "legacy product placeholder missing: {text}");
    fn refresh_center(shape: &egui::epaint::Shape) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == "刷新项目" => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(refresh_center),
            _ => None,
        }
    }
    let pos = output.shapes.iter().find_map(|s| refresh_center(&s.shape)).expect("explicit refresh action must render");
    for pressed in [true, false] {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(workbench_viewport()),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
    }
    wait(&mut app, |s| !s.projects[0].project_path.is_empty() && !s.projects[0].product_path.is_empty());
    let snapshot = app.snapshot();
    let project = &snapshot.projects[0];
    assert!(Path::new(&project.project_path).is_dir());
    assert!(Path::new(&project.product_path).is_dir());
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains(&format!("项目目录：{}", project.project_path)));
    assert!(text.contains(&format!("产物目录：{}", project.product_path)));
    assert!(project.actions.is_empty());
    assert!(snapshot.runs.is_empty());
}
// Import and confirmation must operate on the actual persisted project, not a UI
// copy or a successful local sample; absent external AO must never invent tasks.
#[test]
fn project_document_import_and_confirmation_render_real_version_and_blocked_split() {
    let t = tempfile::tempdir().unwrap();
    let document = t.path().join("final-design.md");
    std::fs::write(&document, "# 已定稿设计\n\n实现库存查询。\n").unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "库存工作台".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let id = app.snapshot().projects[0].id.clone();
    app.send("import".into(), UiCommand::ProjectImport { project_id: id.clone(), path: document });
    wait(&mut app, |s| s.projects[0].document.is_some());
    let snapshot = app.snapshot();
    let doc = snapshot.projects[0].document.as_ref().unwrap();
    assert_eq!(doc.version, 1);
    assert!(!doc.confirmed);
    let output = seek_text(&mut app, &ctx, "实现库存查询。");
    let text = rendered_text(&output);
    assert!(text.contains("实现库存查询。"), "document preview missing: {text}");
    let version_text = rendered_text(&seek_text(&mut app, &ctx, "U1"));
    assert!(version_text.contains("U1"), "document version marker missing: {version_text}");
    assert!(text.contains(&doc.sha256));
    app.send("confirm".into(), UiCommand::ProjectConfirm { project_id: id.clone(), version: doc.version, sha256: doc.sha256.clone() });
    wait(&mut app, |s| s.projects[0].document.as_ref().is_some_and(|d| d.confirmed));
    app.send("split".into(), UiCommand::ProjectSplit { project_id: id });
    wait(&mut app, |s| !s.projects[0].blockers.is_empty());
    let snapshot = app.snapshot();
    assert!(snapshot.projects[0].tasks.is_empty(), "missing external AO must not manufacture tasks");
    assert!(!snapshot.projects[0].can_start);
    assert!(!render(&mut app, &ctx).shapes.is_empty());
}
// Exercise egui pointer events against the actual widget, not Workbench::send.
// Removing the create-button command must leave the persisted projects empty.
#[test]
fn clicking_new_project_reaches_real_persisted_core() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    go_to_projects(&mut app, &ctx);
    render(&mut app, &ctx);
    // 创建入口是 painter 图标（无文本形状）：按 id 读回 response，点矩形中心。
    // 默认名「新项目」已填好，图标 enabled，点击即派发 ProjectCreate。
    let pos = ctx.read_response(egui::Id::new("project-create-icon")).expect("new project icon must render").rect.center();
    for pressed in [true, false] {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 768.))),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
    }
    wait(&mut app, |s| s.projects.len() == 1);
    assert!(!app.snapshot().projects[0].id.is_empty());
    assert!(app.snapshot().projects[0].document.is_none());
}
// 向导输入框「美观大方」钉扎（2026-12-29 用户反馈③）：定稿设计页的路径输入
// 在右窗格内全宽、左对齐，且纵向留白比 egui 默认更舒展（更高的可点区域）。
#[test]
fn wizard_document_path_input_is_full_width_and_roomy() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("create".into(), UiCommand::ProjectCreate { name: "输入观感".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let output = render(&mut app, &ctx);
    let rect = ctx.read_response(egui::Id::new("doc-path-input")).expect("document path input must render").rect;
    eprintln!("DEBUG path rect {rect:?}");
    assert!(rect.left() >= 255., "input must live in the right pane, left-aligned with section content: {rect:?}");
    assert!(rect.width() >= 500., "path input must span the pane, not hug the label: {rect:?}");
    assert!(rect.height() >= 39., "path input must be roomy (roomier vertical padding than the egui default): {rect:?}");
}
// 输入观感统一（2026-12-29 用户反馈③「其他页面依次推理」）：左栏项目名称框
// 与向导主输入同样舒展（12px 内边距高度），不是 egui 默认贴边窄条。
#[test]
fn project_name_input_is_roomy() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    dismiss_first_launch_settings(&mut app, &ctx);
    go_to_projects(&mut app, &ctx);
    let _ = render(&mut app, &ctx);
    let rect = ctx.read_response(egui::Id::new("project-name-input")).expect("project name input must render on the projects page").rect;
    eprintln!("DEBUG name rect {rect:?}");
    assert!(rect.height() >= 39., "project name input must be roomy, not a default strip: {rect:?}");
}
// 技能页的 ZIP 导入输入同样舒展；宽度保持 320（右侧还有三个按钮，不铺满）。
#[test]
fn skill_zip_input_is_roomy() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    dismiss_first_launch_settings(&mut app, &ctx);
    app.set_page_for_test(desktop::Page::Skills);
    let _ = render(&mut app, &ctx);
    let rect = ctx.read_response(egui::Id::new("skill-zip-input")).expect("skill zip input must render on the skills page").rect;
    eprintln!("DEBUG zip rect {rect:?}");
    assert!(rect.height() >= 39., "skill zip input must be roomy, not a default strip: {rect:?}");
}
// 次要表面收尾（2026-12-29）：任务诊断里 can_abandon 的 run 必须给出与其它
// 输入同构的 39px 房间；显式 id 供测试读回（id_salt 会被持久化混合读不到）。
#[test]
fn abandon_reason_input_is_roomy_in_diagnostics() {
    let ctx = egui::Context::default();
    let mut app = b6_app(&ctx);
    dismiss_first_launch_settings(&mut app, &ctx);
    let mut run = b6_run("pinned-project", "running");
    run.can_abandon = true;
    let mut state = b6_snapshot(vec![]);
    state.runs.push(run);
    app.set_snapshot_for_test(state);
    app.set_diagnostics_for_test(true);
    click_label(&mut app, &ctx, "project-work-v1\nrunning  第 1 次\nrun-running");
    click_label(&mut app, &ctx, "放弃任务…");
    let _ = render(&mut app, &ctx);
    let rect = ctx.read_response(egui::Id::new("abandon-reason-input")).expect("abandon reason input must render with an explicit id after 放弃任务…").rect;
    eprintln!("DEBUG abandon rect {rect:?}");
    assert!(rect.height() >= 39., "abandon reason input must be roomy, not a default strip: {rect:?}");
}
// 项目诊断的「执行依赖配置」里 config 路径输入同样要房间的输入，不许默认窄条。
#[test]
fn diagnostics_config_path_input_is_roomy() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("create".into(), UiCommand::ProjectCreate { name: "诊断输入".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    expand_project_directories(&mut app, &ctx);
    click_label(&mut app, &ctx, "执行依赖配置");
    let _ = render(&mut app, &ctx);
    let rect = ctx.read_response(egui::Id::new("config-path-input")).expect("config path input must render with an explicit id inside 执行依赖配置").rect;
    eprintln!("DEBUG config rect {rect:?}");
    assert!(rect.height() >= 39., "diagnostics config path input must be roomy, not a default strip: {rect:?}");
}
// 文字精简盘点（2026-12-29）唯一候选：技能页底部 changelog 式导航说明
// （「入口保留/直达此页」是开发者措辞，对用户无操作价值），必须收短。
#[test]
fn skills_page_footer_copy_is_trimmed() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    dismiss_first_launch_settings(&mut app, &ctx);
    app.set_page_for_test(desktop::Page::Skills);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("技能导入、列表与绑定。"), "skills footer must keep the functional line: {text}");
    assert!(!text.contains("左栏入口保留"), "skills footer must drop changelog-speak navigation note: {text}");
    assert!(!text.contains("直达此页"), "skills footer must drop changelog-speak navigation note: {text}");
}
// 苹果设计语言（用户 2026-12-30 指令：深色底 + apple.com.cn 风格）：
// 胶囊按钮、苹果深色蓝、发丝线、三级排版、疏朗间距——token 层一次到位。
#[test]
fn design_tokens_follow_apple_dark_language() {
    let t = tempfile::tempdir().unwrap();
    let (_app, ctx) = app(&t.path().join("state"), Mode::Local);
    let style = (*ctx.style_of(egui::Theme::Dark)).clone();
    // 苹果深色蓝作为唯一强调色（主按钮/链接/当前步标记）。
    assert_eq!(style.visuals.hyperlink_color, egui::Color32::from_rgb(10, 132, 255), "accent must be Apple dark-mode blue");
    // 按钮胶囊化：交互态统一大圆角 + 加大内边距。
    assert_eq!(style.visuals.widgets.inactive.corner_radius, egui::CornerRadius::same(18), "buttons must be pill-shaped");
    assert_eq!(style.visuals.widgets.hovered.corner_radius, egui::CornerRadius::same(18), "buttons must be pill-shaped");
    assert_eq!(style.spacing.button_padding, egui::vec2(16., 9.), "roomier pill padding");
    // 疏朗间距（苹果留白比例）。
    assert_eq!(style.spacing.item_spacing, egui::vec2(12., 10.));
    // 排版层级：大标题更大气，正文更轻。
    assert_eq!(style.text_styles[&egui::TextStyle::Heading], egui::FontId::proportional(24.));
    assert_eq!(style.text_styles[&egui::TextStyle::Body], egui::FontId::proportional(15.));
    // 窗口/弹窗更圆润。
    assert_eq!(style.visuals.window_corner_radius, egui::CornerRadius::same(14));
    // 发丝线：分隔更安静（苹果 separator 深色系）。
    assert_eq!(style.visuals.widgets.noninteractive.bg_stroke.color, egui::Color32::from_rgb(58, 58, 62));
}
// A dropped file must become an explicit import action, never an automatic
// import/confirmation or a sample dispatch. File content still comes from core.
#[test]
fn dropping_document_waits_for_explicit_import_and_keeps_original_text() {
    #[derive(Debug)]
    struct NativeDrop(std::path::PathBuf);
    impl egui::DroppedFile for NativeDrop {
        fn path(&self) -> &std::path::Path { &self.0 }
        fn bytes(&self) -> Result<Vec<u8>, String> { panic!("GUI must not read dropped-file bytes") }
    }
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("original.md");
    std::fs::write(&path, "# 原始设计\n保留原文，不执行固定样例。\n").unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("create".into(), UiCommand::ProjectCreate { name: "文件拖放".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(workbench_viewport()),
        dropped_files: vec![std::sync::Arc::new(NativeDrop(path))],
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    output.textures_delta.clear();
    assert!(app.snapshot().projects[0].document.is_none(), "drop must not auto-import");
    fn import_center(shape: &egui::epaint::Shape) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == "导入设计文档" => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(import_center),
            _ => None,
        }
    }
    let output = seek_text(&mut app, &ctx, "导入设计文档");
    let pos = output.shapes.iter().find_map(|s| import_center(&s.shape)).expect("import action must render after drop settles");
    for pressed in [true, false] {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(workbench_viewport()),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
    }
    wait(&mut app, |s| s.projects[0].document.is_some());
    let snapshot = app.snapshot();
    let doc = snapshot.projects[0].document.as_ref().unwrap();
    assert_eq!(doc.text, "# 原始设计\n保留原文，不执行固定样例。\n");
    assert!(!doc.confirmed);
    assert!(snapshot.runs.is_empty());
}
#[test]
fn real_service_ui_actions_retain_unknown_sum_until_owner_admission() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    assert_eq!(app.snapshot().readiness, Readiness::NotStarted);
    let output = render(&mut app, &ctx);
    assert!(rendered_text(&output).contains("● 本地"), "local mode must be visible before startup");
    app.send("start".into(), UiCommand::StartLocal);
    assert_eq!(app.pending_count(), 1);
    wait(&mut app, |s| s.readiness == Readiness::Ready);
    app.send("dispatch:sum-native-v1".into(), UiCommand::Dispatch { template: "sum-native-v1".into() });
    wait(&mut app, |s| s.runs.iter().any(|r|
        r.run.status == "unknown"
            && r.run.detail["verification"]["state"] == "owner_evidence_required"
    ));
    let snapshot = app.snapshot();
    assert_eq!(snapshot.runs.len(), 1);
    let run = &snapshot.runs[0].run;
    assert_eq!(run.detail["report"]["sum"], 6);
    assert!(run.detail["verification"]["passed"].is_null());
    assert_eq!(snapshot.nodes[0].used, 1, "observer evidence must retain the assignment");
    assert_eq!(app.receipt_count(), 2);
    assert!(!render(&mut app, &ctx).shapes.is_empty());
}
#[test]
fn control_fixture_cancel_retains_pending_until_owner_evidence() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("start".into(), UiCommand::StartLocal);
    wait(&mut app, |s| s.readiness == Readiness::Ready);
    app.send("dispatch:control-native-v1".into(), UiCommand::Dispatch { template: "control-native-v1".into() });
    wait(&mut app, |s| !s.approvals.is_empty());
    let snapshot = app.snapshot();
    let approval = &snapshot.approvals[0];
    let command = desktop::approval::decision_command(approval, "allow_once", snapshot.observed_at).unwrap();
    let id = approval.run_id.clone();
    app.send(format!("decide:{id}"), command);
    wait(&mut app, |s| s.approvals.is_empty());
    app.send(format!("cancel:{id}"), UiCommand::Cancel { run_id: id.clone() });
    wait(&mut app, |s| s.runs.iter().any(|r|
        r.run.id == id
            && r.run.status == "cancel_pending"
            && r.run.detail["verification"]["state"] == "owner_evidence_required"
    ));
    let snapshot = app.snapshot();
    let run = snapshot.runs.iter().find(|r| r.run.id == id).unwrap();
    assert_eq!(run.run.detail["verification"]["child_exit_code"], 2);
    assert_eq!(run.run.detail["verification"]["passed"], false);
    assert_eq!(snapshot.nodes[0].used, 1, "cancelled observer evidence must retain the assignment");
    assert_eq!(app.receipt_count(), 4);
    assert!(!render(&mut app, &ctx).shapes.is_empty());
}
#[test]
fn failed_command_clears_only_matching_pending_and_real_mode_never_starts_fixture() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("must-not-exist");
    let (mut app, ctx) = app(&path, Mode::Real);
    assert_eq!(app.snapshot().readiness, Readiness::NotReady);
    app.send("dispatch:sum-v1".into(), UiCommand::Dispatch { template: "sum-v1".into() });
    wait(&mut app, |s| s.readiness == Readiness::NotReady);
    assert_eq!(app.receipt_count(), 1);
    assert!(!path.exists());
    assert!(!render(&mut app, &ctx).shapes.is_empty());
}

fn close_frame(app: &mut desktop::Workbench, ctx: &egui::Context) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 768.))),
        viewports: std::iter::once((
            egui::ViewportId::ROOT,
            egui::ViewportInfo { events: vec![egui::ViewportEvent::Close], ..Default::default() },
        )).collect(),
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    output.textures_delta.clear();
    output
}

fn root_commands(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
    output.viewport_output.get(&egui::ViewportId::ROOT).map_or(&[], |viewport| viewport.commands.as_slice())
}

/// T3: the manager leaves one record in its `--state-dir` so a harness that
/// only sees a timeout can read why, instead of guessing.
fn exit_status(state: &Path) -> serde_json::Value {
    let path = state.join("manager-exit-status.json");
    let raw = std::fs::read(&path).unwrap_or_else(|error| panic!("{} missing: {error}", path.display()));
    serde_json::from_slice(&raw).unwrap()
}

#[test]
fn normal_close_stops_and_drains_service_before_emitting_close() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Real);
    let open = exit_status(t.path());
    assert_eq!(open["schema"], "manager-exit-status/1");
    assert_eq!(open["state"], "OPEN", "a started manager records that it is open");
    assert_eq!(open["pid"], std::process::id());
    assert!(open["exit_code"].is_null(), "no exit code before a close is requested");

    let first = close_frame(&mut app, &ctx);
    assert!(!root_commands(&first).contains(&egui::ViewportCommand::Close), "close must wait for stopped snapshot");
    assert!(root_commands(&first).contains(&egui::ViewportCommand::CancelClose), "normal close must hold the viewport open while service stops");

    let until = Instant::now() + Duration::from_secs(2);
    let mut emitted = false;
    while Instant::now() < until {
        let output = render(&mut app, &ctx);
        if root_commands(&output).contains(&egui::ViewportCommand::Close) {
            emitted = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(emitted, "normal close did not emit Close after service stop");
    assert_eq!(app.snapshot().readiness, Readiness::Stopped);
    assert!(!app.snapshot().running);
    assert_eq!(app.pending_count(), 0);
    let closed = exit_status(t.path());
    assert_eq!(closed["state"], "CLOSED");
    assert_eq!(closed["reason"], "NORMAL", "a close with nothing unfinished is a normal close");
    assert_eq!(closed["exit_code"], 0, "the record states the code the manager exits with");
}

#[test]
fn a_close_waiting_on_confirmation_is_recorded_as_close_confirm_pending() {
    use agentranch::core::projects::Projects;
    let t = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(t.path()).unwrap();
    projects.command(UiCommand::ProjectCreate { name: "已有项目".into() }).unwrap();
    drop(projects);
    let (mut app, ctx) = app(t.path(), Mode::Real);
    wait(&mut app, |s| s.projects.len() == 1);

    // Keep one receipt in flight so a close must ask for confirmation.
    let db = rusqlite::Connection::open(t.path().join("project-workflow/controller.sqlite")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    app.send("create-pending".into(), UiCommand::ProjectCreate { name: "待回执项目".into() });
    close_frame(&mut app, &ctx);
    let pending = exit_status(t.path());
    assert_eq!(pending["state"], "CLOSE_CONFIRM_PENDING", "the confirmation modal is visible, not a plain timeout");
    assert_eq!(pending["pending"], 1);
    assert!(pending["exit_code"].is_null(), "a live process must not claim an exit code");

    click_close_dialog(&mut app, &ctx, "继续查看");
    assert_eq!(exit_status(t.path())["state"], "OPEN", "dismissing the modal withdraws the pending record");

    close_frame(&mut app, &ctx);
    click_close_dialog(&mut app, &ctx, "仍然关闭");
    let closing = exit_status(t.path());
    assert_eq!(closing["state"], "CLOSING");
    assert_eq!(closing["reason"], "CONFIRMED", "only an explicit confirmation closes with unfinished work");

    db.execute_batch("ROLLBACK").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let output = render(&mut app, &ctx);
        if root_commands(&output).contains(&egui::ViewportCommand::Close) { break; }
        assert!(Instant::now() < until, "confirmed close did not converge");
        std::thread::sleep(Duration::from_millis(10));
    }
    let closed = exit_status(t.path());
    assert_eq!(closed["state"], "CLOSED");
    assert_eq!(closed["reason"], "CONFIRMED");
    assert_eq!(closed["exit_code"], 0);
}

fn click_close_dialog(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::FullOutput {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|s| center(s, label)),
            _ => None,
        }
    }
    render(app, ctx);
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|s| center(&s.shape, label)).unwrap_or_else(|| panic!("missing close-dialog action: {label}"));
    let mut last = output;
    for pressed in [true, false] {
        last = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 768.))),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        last.textures_delta.clear();
    }
    last
}

#[test]
fn normal_close_pending_confirmation_can_cancel_then_waits_for_accepted_receipt() {
    use agentranch::core::projects::Projects;
    let t = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(t.path()).unwrap();
    projects.command(UiCommand::ProjectCreate { name: "已有项目".into() }).unwrap();
    drop(projects);
    let (mut app, ctx) = app(t.path(), Mode::Real);
    wait(&mut app, |s| s.projects.len() == 1);

    // Hold this fresh fixture's ledger so the real accepted command cannot finish
    // before the confirmation interaction. No service or GUI internals are mocked.
    let db = rusqlite::Connection::open(t.path().join("project-workflow/controller.sqlite")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    app.send("create-pending".into(), UiCommand::ProjectCreate { name: "待回执项目".into() });
    let first = close_frame(&mut app, &ctx);
    assert!(root_commands(&first).contains(&egui::ViewportCommand::CancelClose));
    assert!(!root_commands(&first).contains(&egui::ViewportCommand::Close));
    assert!(rendered_text(&render(&mut app, &ctx)).contains("仍有未完成工作"));
    assert_eq!(app.pending_count(), 1);

    click_close_dialog(&mut app, &ctx, "继续查看");
    let continued = render(&mut app, &ctx);
    assert!(!rendered_text(&continued).contains("仍有未完成工作"));
    assert!(app.snapshot().running, "cancelled close must not stop the service");
    assert_eq!(app.pending_count(), 1);

    close_frame(&mut app, &ctx);
    let confirmed = click_close_dialog(&mut app, &ctx, "仍然关闭");
    assert!(!root_commands(&confirmed).contains(&egui::ViewportCommand::Close), "confirmation cannot bypass pending receipt drain");
    let stopping = render(&mut app, &ctx);
    assert!(rendered_text(&stopping).contains("正在关闭工作台"));
    assert!(!root_commands(&stopping).contains(&egui::ViewportCommand::Close));
    assert_eq!(app.pending_count(), 1);
    app.send("must-not-run".into(), UiCommand::ProjectCreate { name: "关闭后不应接受".into() });
    assert_eq!(app.pending_count(), 1, "closing cannot accept a new action");

    db.execute_batch("ROLLBACK").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let output = render(&mut app, &ctx);
        if root_commands(&output).contains(&egui::ViewportCommand::Close) { break; }
        assert!(Instant::now() < until, "confirmed close did not converge");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.pending_count(), 0);
    assert_eq!(app.receipt_count(), 1);
    assert_eq!(app.snapshot().readiness, Readiness::Stopped);
    assert!(!app.snapshot().running);
}

#[test]
fn new_with_backend_falls_back_to_inproc_when_no_daemon_or_api() {
    // No --api and no api-endpoint.json under the state dir: the workbench must
    // construct an in-process engine rather than fail, so a double-click works.
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("real");
    let ctx = egui::Context::default();
    let mut app = desktop::Workbench::new_with_backend_for_test(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        None, false, &ctx,
    ).unwrap();
    let snapshot = app.snapshot();
    assert_eq!(snapshot.mode, Mode::Real);
}

#[test]
fn agentranch_backend_inproc_forces_inproc_even_with_a_stale_endpoint_file() {
    // A stale api-endpoint.json pointing at a dead port would make discovery
    // fail; AGENTRANCH_BACKEND=inproc must bypass discovery entirely.
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("real");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("api-endpoint.json"),
        br#"{"schema":"api-endpoint/1","url":"http://127.0.0.1:1","pid":1,"started_at":0,"instance_id":"00000000-0000-0000-0000-000000000000"}"#).unwrap();
    let ctx = egui::Context::default();
    let mut app = desktop::Workbench::new_with_backend_for_test(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        None, true, &ctx,
    ).unwrap();
    assert_eq!(app.snapshot().mode, Mode::Real);
}

// ---------------------------------------------------------------------------
// M2: an HTTP client must NOT hang the close flow on a stopped snapshot.
// ---------------------------------------------------------------------------

use agentranch::api::backend::Backend;
use agentranch::core::service::{AppSnapshot, CommandResult, LiveOutputEvent, SubmitError};
use std::sync::Arc;

/// A Backend that models the HTTP client: its snapshot stays `running` (the
/// daemon outlives the window) and it does not wait for a stop on close.
struct HttpLikeBackend { snapshot: Arc<AppSnapshot> }
impl Backend for HttpLikeBackend {
    fn try_submit(&self, _command: UiCommand) -> Result<u64, SubmitError> { Ok(1) }
    fn drain_updates(&mut self) -> (Vec<LiveOutputEvent>, Vec<CommandResult>) { (Vec::new(), Vec::new()) }
    fn snapshot(&mut self) -> Arc<AppSnapshot> { self.snapshot.clone() }
    fn disconnect(&self) {}
    fn waits_for_stop_on_close(&self) -> bool { false }
}

fn running_snapshot() -> AppSnapshot {
    serde_json::from_value(serde_json::json!({
        "mode": "real", "role": "client", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0, "projects": [],
        "gateway": null, "provision_ledger": null
    })).unwrap()
}

#[test]
fn http_backed_client_closes_immediately_without_waiting_for_a_stopped_daemon() {
    // The daemon keeps running, so snapshot.running stays true forever. A client
    // whose backend reports waits_for_stop_on_close=false must still emit Close
    // promptly instead of hanging on "正在关闭工作台".
    let t = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let backend = HttpLikeBackend { snapshot: Arc::new(running_snapshot()) };
    let mut app = desktop::Workbench::from_backend_for_test(Box::new(backend), &ctx, t.path().display().to_string());

    let first = close_frame(&mut app, &ctx);
    assert!(root_commands(&first).contains(&egui::ViewportCommand::CancelClose), "the frame that observes Close cancels it");
    // Because the client does not wait for a stopped daemon, it emits Close in
    // the same frame it begins closing, even though snapshot.running stays true.
    assert!(root_commands(&first).contains(&egui::ViewportCommand::Close),
        "HTTP client must close immediately without waiting for a stopped snapshot");
    assert!(app.snapshot().running, "the daemon is still running; the client did not wait for it");
}

// The sessions page is a first-class destination, not a buried sub-tab: the
// toolbar must offer it in every mode, and returning must restore the project
// workflow. Diagnostics mode renders no other “会话” entry, so this navigation
// can only succeed through the toolbar button itself.
#[test]
fn toolbar_terminal_entry_opens_first_class_terminal_page_and_back_restores_projects() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    go_to_projects(&mut app, &ctx);
    let projects = rendered_text(&render(&mut app, &ctx));
    // 新建入口改为图标后（无文本形状），项目页标记改用左栏名称输入框的 hint。
    assert!(projects.contains("项目名称"), "projects page must be open first: {projects}");
    click_label(&mut app, &ctx, "终端");
    let terminal = rendered_text(&render(&mut app, &ctx));
    assert!(terminal.contains("☁"), "toolbar 终端 must open the first-class terminal page: {terminal}");
    assert!(!terminal.contains("项目名称"), "terminal page must be mutually exclusive with the project page: {terminal}");
    click_label(&mut app, &ctx, "项目");
    let restored = rendered_text(&render(&mut app, &ctx));
    assert!(restored.contains("项目名称"), "returning from terminal must restore the project workflow: {restored}");
    // The diagnostics entry lives at the 待办 page bottom since the four-page IA.
    click_label(&mut app, &ctx, "待办");
    let todo = rendered_text(&render(&mut app, &ctx));
    assert!(todo.contains("高级 · 本地诊断"), "the 待办 page must keep the diagnostics entry reachable: {todo}");
}

// Review Focus：终端页与项目页互斥、且切走再切回后项目页状态（选中项目、详情）
// 原样保留。选中一个项目后往返终端页，详情页必须原样回来，而不是退回欢迎页。
#[test]
fn terminal_round_trip_preserves_selected_project_detail() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "保留态项目".into() });
    wait(&mut app, |s| s.projects.len() == 1);
    go_to_projects(&mut app, &ctx);
    let detail = rendered_text(&render(&mut app, &ctx));
    // 删除入口移到左栏图标后，详情页标记改用头部渲染的项目名。
    assert!(detail.contains("保留态项目"), "the created project's detail page must be open first: {detail}");
    click_label(&mut app, &ctx, "终端");
    let terminal = rendered_text(&render(&mut app, &ctx));
    assert!(terminal.contains("☁"), "terminal page must open over the project detail: {terminal}");
    assert!(!terminal.contains("保留态项目"), "terminal page must hide the project detail entirely: {terminal}");
    click_label(&mut app, &ctx, "项目");
    let restored = rendered_text(&render(&mut app, &ctx));
    assert!(restored.contains("保留态项目"), "returning must restore the selected project's detail page: {restored}");
    assert!(!restored.contains("☁"), "terminal page must be left after returning: {restored}");
}

// 603b858 回归（四页 IA 版）：诊断视图打开时，顶栏“项目”页签必须真正退出诊断
// 回到项目页，用户永远不会被锁在诊断视图里。
#[test]
fn toolbar_project_tab_exits_diagnostics_back_to_projects() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_diagnostics_for_test(true);
    let diagnostics = rendered_text(&render(&mut app, &ctx));
    assert!(diagnostics.contains("任务诊断"), "diagnostics mode must be open first: {diagnostics}");
    assert!(!diagnostics.contains("项目名称"), "diagnostics must hide the novice project page: {diagnostics}");
    click_label(&mut app, &ctx, "项目");
    let restored = rendered_text(&render(&mut app, &ctx));
    assert!(restored.contains("项目名称"), "项目 tab must return to the project workflow: {restored}");
    assert!(!restored.contains("任务诊断"), "diagnostics must be closed by the 项目 tab: {restored}");
}

#[test]
fn delete_project_button_opens_confirmation_and_clears_the_project() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    app.send("project-create".into(), UiCommand::ProjectCreate { name: "待删除项目".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let id = app.snapshot().projects[0].id.clone();
    let root = std::path::PathBuf::from(&app.snapshot().projects[0].project_path);
    // 删除入口移到左栏图标（2026-12-29 用户反馈②）：点图标弹确认框。
    // Modal 首帧只注册不绘制（egui Modal 坑），先渲染一帧再读文本。
    let trash = ctx.read_response(egui::Id::new("project-delete-icon")).expect("delete icon must render").rect.center();
    for pressed in [true, false] {
        let mut out = ctx.run_ui(egui::RawInput {
            screen_rect: Some(workbench_viewport()),
            events: vec![
                egui::Event::PointerMoved(trash),
                egui::Event::PointerButton { pos: trash, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
            ],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        out.textures_delta.clear();
    }
    let modal = rendered_text(&render(&mut app, &ctx));
    assert!(modal.contains("暂停并删除"), "confirmation must offer pause-then-delete: {modal}");
    assert!(modal.contains("强制清空删除"), "confirmation must offer force-clear: {modal}");
    click_label(&mut app, &ctx, "取消删除");
    assert!(!rendered_text(&render(&mut app, &ctx)).contains("强制清空删除"), "cancel must close the modal");
    // 点图标重新打开，再走完删除。
    for pressed in [true, false] {
        let mut out = ctx.run_ui(egui::RawInput {
            screen_rect: Some(workbench_viewport()),
            events: vec![
                egui::Event::PointerMoved(trash),
                egui::Event::PointerButton { pos: trash, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
            ],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        out.textures_delta.clear();
    }
    click_label(&mut app, &ctx, "暂停并删除");
    wait(&mut app, |s| s.projects.iter().all(|p| p.id != id));
    assert!(!root.exists(), "managed directory must be cleared after delete");
}

// ---- B6: 项目页归属与机群行（快照驱动渲染，不派发命令） ----
use agentranch::config::Actor;
use agentranch::core::{
    direct_work::{PlanStep, Progress, CONTRACT_VERSION},
    projects::{DocumentSnapshot, ProjectSnapshot},
    service::{GatewayView, RunView},
    store::Run,
};

fn b6_gateway(worker_id: &str, used_slots: u32) -> GatewayView {
    GatewayView {
        worker_id: worker_id.into(),
        host: "192.0.2.10".into(),
        remote_verified: false,
        preflight_passed: true,
        credentials_available: true,
        used_slots,
        artifact_sha256: "c".repeat(64),
    }
}

fn b6_plan() -> Vec<PlanStep> {
    vec![PlanStep { path: "index.html".into(), responsibility: "页面".into() }]
}

fn b6_project(id: &str, name: &str, pinned: Option<&str>, active: bool) -> ProjectSnapshot {
    ProjectSnapshot {
        direct: Some(Progress {
            version: CONTRACT_VERSION,
            sha256: "b".repeat(64),
            plan: b6_plan(),
            completed: vec![],
            active: if active { Some("develop".into()) } else { None },
            pending_save: None,
            artifact_dir: None,
            artifact_files: vec![],
            failed: None,
            step_attempts: Default::default(),
            previous_failure_code: None,
            project_requests: 1,
            contract_version: CONTRACT_VERSION,
            document: None,
            pinned_worker: pinned.map(str::to_owned),
        }),
        plan: b6_plan(),
        id: id.into(),
        name: name.into(),
        phase: "confirmed".into(),
        project_path: "C:\\internal\\project".into(),
        product_path: "C:\\internal\\product".into(),
        document: Some(DocumentSnapshot {
            version: 3,
            filename: "design.md".into(),
            sha256: "b".repeat(64),
            text: "# 结算设计\n".into(),
            confirmed: true,
        }),
        tasks: vec![],
        actions: vec![],
        blockers: vec![],
        can_confirm: false,
        can_split: true,
        can_start: false,
        can_test: false,
        can_repair: false,
        can_accept: false,
        newer_document: false,
    }
}

fn b6_run(id: &str, status: &str) -> RunView {
    RunView {
        run: Run {
            id: format!("run-{status}"),
            owner: Actor::Local(id.into()),
            template: "project-work-v1".into(),
            status: status.into(),
            attempt: 1,
            epoch: "epoch-fixture".into(),
            session: None,
            spawn_intent: true,
            deadline: 4000,
            detail: serde_json::json!({"project_work": {"project_id": id}}),
        },
        read_only: false,
        can_status: true,
        can_approvals: false,
        can_decide: false,
        can_report: false,
        can_retry: false,
        can_cancel: true,
        can_query: false,
        can_takeover: false,
        can_abandon: false,
        disabled_reason: None,
    }
}

fn b6_snapshot(gateways: Vec<GatewayView>) -> AppSnapshot {
    AppSnapshot {
        mode: Mode::Real,
        role: "test".into(),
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
        projects: vec![],
        gateways,
        provision_ledger: None,
        remote_sessions: vec![],
        queued_projects: vec![],
    }
}

fn b6_app(ctx: &egui::Context) -> desktop::Workbench {
    let root = tempfile::tempdir().unwrap();
    // Leak only the test directory handle so the service keeps a valid state
    // path for the whole render; no remote operation is started.
    let path = Box::leak(Box::new(root)).path().join("ui");
    desktop::Workbench::new(
        ServiceOptions { mode: Mode::Real, state_dir: path, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        ctx,
    ).unwrap()
}

#[test]
fn project_page_shows_pinned_worker_for_running_project() {
    let ctx = egui::Context::default();
    let mut app = b6_app(&ctx);
    let mut state = b6_snapshot(vec![b6_gateway("worker-a", 1)]);
    state.projects.push(b6_project("pinned-project", "结算项目A", Some("worker-a"), true));
    state.runs.push(b6_run("pinned-project", "running"));
    go_to_projects(&mut app, &ctx);
    app.set_snapshot_for_test(state);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("worker-a（钉定）"), "pinned worker attribution missing from project page: {text}");
    assert!(text.contains("占用中（1 个名额）"), "busy fleet row must show slot usage: {text}");
    assert!(text.contains("当前项目：结算项目A"), "fleet row must attribute the current project: {text}");

    // 队列提示：钉定机被占用、项目在队首等待时，项目页必须明说排队状态。
    let mut queued = b6_snapshot(vec![b6_gateway("worker-a", 1)]);
    queued.projects.push(b6_project("pinned-project", "结算项目A", Some("worker-a"), true));
    queued.queued_projects.push("pinned-project".into());
    let mut queued_app = b6_app(&ctx);
    queued_app.set_snapshot_for_test(queued);
    let queued_text = rendered_text(&render(&mut queued_app, &ctx));
    assert!(queued_text.contains("已排队"), "queued project must show the queue hint: {queued_text}");
}

#[test]
fn fleet_rows_show_each_worker_usage_and_current_project() {
    let ctx = egui::Context::default();
    let mut app = b6_app(&ctx);
    let mut state = b6_snapshot(vec![b6_gateway("worker-a", 1), b6_gateway("worker-b", 0)]);
    state.projects.push(b6_project("project-a", "结算项目A", Some("worker-a"), true));
    state.runs.push(b6_run("project-a", "running"));
    state.projects.push(b6_project("project-b", "结算项目B", Some("worker-b"), false));
    app.set_snapshot_for_test(state);
    let text = rendered_text(&render(&mut app, &ctx));
    // 方案 A（2026-12-28）：主界面只剩顶栏状态点（有项目执行中 → “执行中”）；
    // 机群行（每台名额占用与当前项目归属）整体移进连接设置弹窗。
    assert!(text.contains("执行中"), "toolbar chip must show the executing state: {text}");
    assert!(!text.contains("占用中（1 个名额）"), "fleet rows must move out of the main screen: {text}");
    // 首启弹窗（空 model base_url 自动打开）会挡住工具栏点击，先关掉再点。
    dismiss_first_launch_settings(&mut app, &ctx);
    click_label(&mut app, &ctx, "设置");
    // egui::Modal 首帧只注册不绘制内容，暖几帧后才能断言弹窗文本。
    for _ in 0..3 { render(&mut app, &ctx); }
    let modal = rendered_text(&render(&mut app, &ctx));
    assert!(modal.contains("worker-a"), "fleet row for worker-a missing: {modal}");
    assert!(modal.contains("占用中（1 个名额）"), "busy usage missing: {modal}");
    assert!(modal.contains("当前项目：结算项目A"), "worker-a attribution missing: {modal}");
    assert!(modal.contains("worker-b"), "fleet row for worker-b missing: {modal}");
    assert!(modal.contains("空闲"), "idle usage missing: {modal}");
    assert!(modal.contains("当前项目：结算项目B"), "worker-b attribution missing: {modal}");
}

// ─── 软光栅取证（2026-12-29）───────────────────────────────────────────────
// headless 环境把 egui 输出的形状光栅成 PNG，肉眼核对布局观感——「美观大方」
// 不由几何断言代答。零新依赖：Mesh 三角形/矩形/线段/圆 + 文本块近似；
// PNG 用 stored-deflate（RFC1951）纯手写。设 AR_WIZARD_PNG_OUT 才生效，平时零开销。
#[test]
fn wizard_page_rasterizes_to_inspectable_png_when_requested() {
    let fixture = app; // 后面 `app` 会被元组变量遮蔽，先存函数别名给设置页分支用。
    // 向导任意页（AR_WIZARD_PAGE_PNG_OUT + AR_WIZARD_PAGE=0..4）：点「下一步 ›」走用户路径。
    if let Some(out_path) = std::env::var("AR_WIZARD_PAGE_PNG_OUT").ok() {
        let page: usize = std::env::var("AR_WIZARD_PAGE").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "输入观感".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        for _ in 0..page { click_label(&mut app, &ctx, "下一步 ›"); }
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write wizard page png");
        println!("PNG written: {out_path}; wizard page {page}");
        if std::env::var("AR_WIZARD_TEXT_DUMP").is_ok() {
            fn walk2(shape: &egui::epaint::Shape, out: &mut Vec<(egui::Pos2, String)>) {
                match shape {
                    egui::epaint::Shape::Vec(list) => for s in list { walk2(s, out); }
                    egui::epaint::Shape::Text(t) => out.push((t.pos, t.galley.job.text.chars().take(60).collect())),
                    _ => {}
                }
            }
            let mut texts = Vec::new();
            for clipped in &output.shapes { walk2(&clipped.shape, &mut texts); }
            texts.sort_by_key(|(pos, _)| (pos.y as i32, pos.x as i32));
            for (pos, text) in texts { println!("text@({:.0},{:.0}) {text:?}", pos.x, pos.y); }
        }
    }
    // 删除确认弹框（AR_DELETE_MODAL_PNG_OUT）：点左栏垃圾桶图标后的一帧。
    if let Some(out_path) = std::env::var("AR_DELETE_MODAL_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "输入观感".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        let _ = render(&mut app, &ctx);
        let pos = ctx.read_response(egui::Id::new("project-delete-icon")).expect("trash icon must render").rect.center();
        for pressed in [true, false] {
            let mut output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(workbench_viewport()),
                events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
                ..Default::default()
            }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
            output.textures_delta.clear();
        }
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write delete modal png");
        println!("PNG written: {out_path}; delete confirm modal");
    }
    // 待办页（AR_TODO_PNG_OUT）。
    if let Some(out_path) = std::env::var("AR_TODO_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.set_page_for_test(desktop::Page::Todo);
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write todo png");
        println!("PNG written: {out_path}; todo page");
    }
    // 设置向导模型页可出 PNG（AR_SETTINGS_PNG_OUT）：第二轮输入美观化的目视核对面。
    if let Some(out_path) = std::env::var("AR_SETTINGS_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        // 真实模式首启自动弹设置弹窗（无 Worker 配置），暖帧后直接渲染。
        // AR_SETTINGS_STEP=N：先点 N 次「下一步」走到对应页（1=Worker 页，5=汇总页）。
        let steps: usize = std::env::var("AR_SETTINGS_STEP").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Real);
        for _ in 0..4 { let _ = render(&mut app, &ctx); }
        for _ in 0..steps { click_label(&mut app, &ctx, "下一步"); }
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write settings png");
        println!("PNG written: {out_path}; settings step {steps}");
    }
    // 欢迎页（AR_WELCOME_PNG_OUT）：「其他页面依次推理」的剩余目视面。
    if let Some(out_path) = std::env::var("AR_WELCOME_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write welcome png");
        println!("PNG written: {out_path}; welcome page");
    }
    // 终端页（AR_TERMINAL_PNG_OUT）：空会话态。
    if let Some(out_path) = std::env::var("AR_TERMINAL_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.set_page_for_test(desktop::Page::Terminal);
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write terminal png");
        println!("PNG written: {out_path}; terminal page");
    }
    // 技能页（AR_SKILLS_PNG_OUT）。
    if let Some(out_path) = std::env::var("AR_SKILLS_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.set_page_for_test(desktop::Page::Skills);
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write skills png");
        println!("PNG written: {out_path}; skills page");
    }
    // 任务诊断放弃输入（AR_ABANDON_PNG_OUT）：本轮 fe4d0c4 刚改的视图，目视核对面。
    if let Some(out_path) = std::env::var("AR_ABANDON_PNG_OUT").ok() {
        let ctx = egui::Context::default();
        let mut app = b6_app(&ctx);
        dismiss_first_launch_settings(&mut app, &ctx);
        let mut run = b6_run("pinned-project", "running");
        run.can_abandon = true;
        let mut state = b6_snapshot(vec![]);
        state.runs.push(run);
        app.set_snapshot_for_test(state);
        app.set_diagnostics_for_test(true);
        click_label(&mut app, &ctx, "project-work-v1\nrunning  第 1 次\nrun-running");
        click_label(&mut app, &ctx, "放弃任务…");
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write abandon png");
        println!("PNG written: {out_path}; abandon reason view");
    }
    // 项目诊断 config 区（AR_CONFIG_PNG_OUT）：本轮 fe4d0c4 刚改的视图。
    if let Some(out_path) = std::env::var("AR_CONFIG_PNG_OUT").ok() {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = fixture(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "输入观感".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        expand_project_directories(&mut app, &ctx);
        click_label(&mut app, &ctx, "执行依赖配置");
        let output = render(&mut app, &ctx);
        let viewport = workbench_viewport();
        let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
        write_png(&out_path, &img).expect("write config png");
        println!("PNG written: {out_path}; config section");
    }
    let Some(out_path) = std::env::var("AR_WIZARD_PNG_OUT").ok() else { return };
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
    dismiss_first_launch_settings(&mut app, &ctx);
    app.send("create".into(), UiCommand::ProjectCreate { name: "输入观感".into() });
    go_to_projects(&mut app, &ctx);
    wait(&mut app, |s| s.projects.len() == 1);
    let output = render(&mut app, &ctx);
    let viewport = workbench_viewport();
    let img = rasterize_output(&output, viewport.width() as usize, viewport.height() as usize);
    write_png(&out_path, &img).expect("write png");
    let rect = ctx.read_response(egui::Id::new("doc-path-input")).expect("doc path input").rect;
    println!("PNG written: {out_path}; {}x{}; doc-path-input rect {rect:?}", img.w, img.h);
    // 文本块转储：定位任何可疑的大片文字区（「文字精简」的取证面）。
    if std::env::var("AR_WIZARD_TEXT_DUMP").is_ok() {
        fn walk(shape: &egui::epaint::Shape, out: &mut Vec<(egui::Pos2, String)>) {
            use egui::epaint::Shape;
            match shape {
                Shape::Vec(list) => for s in list { walk(s, out); }
                Shape::Text(t) => out.push((t.pos, t.galley.job.text.chars().take(60).collect())),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes { walk(&clipped.shape, &mut texts); }
        let mut texts: Vec<_> = texts.into_iter().filter(|(pos, _)| pos.y >= 430. && pos.y <= 950.).collect();
        texts.sort_by_key(|(pos, _)| (pos.y as i32, pos.x as i32));
        for (pos, text) in texts { println!("text@({:.0},{:.0}) {text:?}", pos.x, pos.y); }
    }
}

// 「文字精简」与「选框左侧」的系统性盘点（2026-12-29）：一个 env 门控测试遍历
// 全部界面面，把每面可见文本按 (y,x) 排序写出文件，供逐字审查冗余文案与对齐。
// 设 AR_TEXT_DUMP_DIR 才生效，平时零开销。
#[test]
fn text_inventory_when_requested() {
    let Some(dir) = std::env::var("AR_TEXT_DUMP_DIR").ok() else { return };
    std::fs::create_dir_all(&dir).unwrap();
    fn dump(app: &mut desktop::Workbench, ctx: &egui::Context, dir: &str, face: &str) {
        let output = render(app, ctx);
        fn walk(shape: &egui::epaint::Shape, out: &mut Vec<(egui::Pos2, String)>) {
            match shape {
                egui::epaint::Shape::Vec(list) => for s in list { walk(s, out); }
                egui::epaint::Shape::Text(t) => out.push((t.pos, t.galley.job.text.clone())),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes { walk(&clipped.shape, &mut texts); }
        texts.retain(|(_, t)| !t.trim().is_empty());
        texts.sort_by_key(|(pos, _)| (pos.y as i32, pos.x as i32));
        let body: String = texts.iter().map(|(p, t)| format!("{:6.0} {:6.0} {}\n", p.y, p.x, t.replace('\n', " ⏎ "))).collect();
        std::fs::write(format!("{dir}/{face}.txt"), body).unwrap();
        println!("dumped {face}: {} lines", texts.len());
    }
    // 欢迎页 / 终端页 / 技能页 / 待办页（同一 Local 应用顺序切页）。
    let t = tempfile::tempdir().unwrap();
    {
        let (mut app, ctx) = app(&t.path().join("state"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        dump(&mut app, &ctx, &dir, "welcome");
        app.set_page_for_test(desktop::Page::Terminal);
        dump(&mut app, &ctx, &dir, "terminal");
        app.set_page_for_test(desktop::Page::Skills);
        dump(&mut app, &ctx, &dir, "skills");
        app.set_page_for_test(desktop::Page::Todo);
        dump(&mut app, &ctx, &dir, "todo");
    }
    // 新建项目四页向导。
    {
        let (mut app, ctx) = app(&t.path().join("state-wizard"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "盘点".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        dump(&mut app, &ctx, &dir, "wizard-page0");
        for page in 1..=3usize {
            click_label(&mut app, &ctx, "下一步 ›");
            dump(&mut app, &ctx, &dir, &format!("wizard-page{page}"));
        }
    }
    // 设置向导：模型页 0 / Worker 页 1 / 汇总页 5。
    for steps in [0usize, 1, 5] {
        let t = tempfile::tempdir().unwrap();
        let (mut app, ctx) = app(&t.path().join("state"), Mode::Real);
        for _ in 0..4 { let _ = render(&mut app, &ctx); }
        for _ in 0..steps { click_label(&mut app, &ctx, "下一步"); }
        dump(&mut app, &ctx, &dir, &format!("settings-step{steps}"));
    }
    // 删除确认弹框。
    {
        let (mut app, ctx) = app(&t.path().join("state-del"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "盘点".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        let _ = render(&mut app, &ctx);
        let pos = ctx.read_response(egui::Id::new("project-delete-icon")).expect("trash icon").rect.center();
        for pressed in [true, false] {
            let mut output = ctx.run_ui(egui::RawInput {
                screen_rect: Some(workbench_viewport()),
                events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
                ..Default::default()
            }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
            output.textures_delta.clear();
        }
        dump(&mut app, &ctx, &dir, "delete-modal");
    }
    // 任务诊断放弃输入视图。
    {
        let ctx = egui::Context::default();
        let mut app = b6_app(&ctx);
        dismiss_first_launch_settings(&mut app, &ctx);
        let mut run = b6_run("pinned-project", "running");
        run.can_abandon = true;
        let mut state = b6_snapshot(vec![]);
        state.runs.push(run);
        app.set_snapshot_for_test(state);
        app.set_diagnostics_for_test(true);
        click_label(&mut app, &ctx, "project-work-v1\nrunning  第 1 次\nrun-running");
        click_label(&mut app, &ctx, "放弃任务…");
        dump(&mut app, &ctx, &dir, "abandon-view");
    }
    // 项目诊断 config 区视图。
    {
        let (mut app, ctx) = app(&t.path().join("state-config"), Mode::Local);
        dismiss_first_launch_settings(&mut app, &ctx);
        app.send("create".into(), UiCommand::ProjectCreate { name: "盘点".into() });
        go_to_projects(&mut app, &ctx);
        wait(&mut app, |s| s.projects.len() == 1);
        expand_project_directories(&mut app, &ctx);
        click_label(&mut app, &ctx, "执行依赖配置");
        dump(&mut app, &ctx, &dir, "config-view");
    }
}

struct RasterImg { w: usize, h: usize, px: Vec<[u8; 3]> }

impl RasterImg {
    fn blend(&mut self, x: usize, y: usize, c: egui::Color32, clip: &egui::Rect) {
        if x >= self.w || y >= self.h { return; }
        let px_x = x as f32 + 0.5; let px_y = y as f32 + 0.5;
        if px_x < clip.left() || px_x > clip.right() || px_y < clip.top() || px_y > clip.bottom() { return; }
        let a = c.a() as u32;
        if a == 0 { return; }
        let px = &mut self.px[y * self.w + x];
        if a == 255 { *px = [c.r(), c.g(), c.b()]; return; }
        for (ch, src) in px.iter_mut().zip([c.r(), c.g(), c.b()]) {
            // egui 颜色是预乘 alpha：out = src + dst*(1-a)
            *ch = (src as u32 + (*ch as u32) * (255 - a) / 255).min(255) as u8;
        }
    }
    fn fill_rect(&mut self, rect: egui::Rect, c: egui::Color32, clip: &egui::Rect) {
        if c.a() == 0 { return; }
        let x0 = rect.left().floor().max(0.) as usize; let x1 = (rect.right().ceil() as usize).min(self.w);
        let y0 = rect.top().floor().max(0.) as usize; let y1 = (rect.bottom().ceil() as usize).min(self.h);
        for y in y0..y1 { for x in x0..x1 { self.blend(x, y, c, clip); } }
    }
    fn stroke_rect(&mut self, rect: egui::Rect, stroke: egui::Stroke, clip: &egui::Rect) {
        if stroke.width <= 0. || stroke.color.a() == 0 { return; }
        let w = stroke.width.max(1.);
        self.fill_rect(egui::Rect::from_min_size(rect.left_top(), egui::vec2(rect.width(), w)), stroke.color, clip);
        self.fill_rect(egui::Rect::from_min_size(egui::Pos2::new(rect.left(), rect.bottom() - w), egui::vec2(rect.width(), w)), stroke.color, clip);
        self.fill_rect(egui::Rect::from_min_size(rect.left_top(), egui::vec2(w, rect.height())), stroke.color, clip);
        self.fill_rect(egui::Rect::from_min_size(egui::Pos2::new(rect.right() - w, rect.top()), egui::vec2(w, rect.height())), stroke.color, clip);
    }
    fn line(&mut self, a: egui::Pos2, b: egui::Pos2, stroke: egui::Stroke, clip: &egui::Rect) {
        if stroke.color.a() == 0 { return; }
        let steps = ((b.x - a.x).hypot(b.y - a.y) * 2.).ceil().max(1.) as usize;
        let half = (stroke.width.max(1.) / 2.).ceil() as i32;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let px = a.x + (b.x - a.x) * t; let py = a.y + (b.y - a.y) * t;
            for dy in -half..=half { for dx in -half..=half {
                let x = (px as i32 + dx) as usize; let y = (py as i32 + dy) as usize;
                self.blend(x, y, stroke.color, clip);
            } }
        }
    }
    fn tri(&mut self, a: egui::Pos2, b: egui::Pos2, c: egui::Pos2, color: egui::Color32, clip: &egui::Rect) {
        if color.a() == 0 { return; }
        let min_x = a.x.min(b.x).min(c.x).floor().max(0.) as usize;
        let max_x = a.x.max(b.x).max(c.x).ceil() as usize;
        let min_y = a.y.min(b.y).min(c.y).floor().max(0.) as usize;
        let max_y = a.y.max(b.y).max(c.y).ceil() as usize;
        let (ax, ay) = (a.x, a.y); let (bx, by) = (b.x, b.y); let (cx, cy) = (c.x, c.y);
        let den = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
        if den.abs() < 1e-6 { return; }
        for y in min_y..max_y.min(self.h) { for x in min_x..max_x.min(self.w) {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let l1 = ((by - cy) * (px - cx) + (cx - bx) * (py - cy)) / den;
            let l2 = ((cy - ay) * (px - cx) + (ax - cx) * (py - cy)) / den;
            let l3 = 1. - l1 - l2;
            if l1 >= -0.001 && l2 >= -0.001 && l3 >= -0.001 { self.blend(x, y, color, clip); }
        } }
    }
}

fn paint_shape(shape: &egui::epaint::Shape, img: &mut RasterImg, clip: &egui::Rect) {
    use egui::epaint::Shape;
    match shape {
        Shape::Noop | Shape::Band(_) | Shape::QuadraticBezier(_) | Shape::CubicBezier(_) | Shape::Callback(_) => {}
        Shape::Vec(list) => for s in list { paint_shape(s, img, clip); }
        Shape::Rect(r) => {
            img.fill_rect(r.rect, r.fill, clip);
            img.stroke_rect(r.rect, r.stroke, clip);
        }
        Shape::LineSegment { points, stroke } => img.line(points[0], points[1], *stroke, clip),
        Shape::Circle(c) => {
            let r = c.radius;
            let bbox = egui::Rect::from_center_size(c.center, egui::vec2(r * 2., r * 2.));
            let x0 = bbox.left().floor().max(0.) as usize; let x1 = (bbox.right().ceil() as usize).min(img.w);
            let y0 = bbox.top().floor().max(0.) as usize; let y1 = (bbox.bottom().ceil() as usize).min(img.h);
            for y in y0..y1 { for x in x0..x1 {
                let d = ((x as f32 + 0.5 - c.center.x).powi(2) + (y as f32 + 0.5 - c.center.y).powi(2)).sqrt();
                if d <= r { img.blend(x, y, c.fill, clip); }
                else if d <= r + c.stroke.width.max(0.) { img.blend(x, y, c.stroke.color, clip); }
            } }
        }
        Shape::Ellipse(_) | Shape::Path(_) => {
            // PathShape（多边形填充用三角扇近似；描边略）。0.37 面板背景基本是 Rect，此项为兜底。
        }
        Shape::Text(t) => {
            // 文本以半透明块表示覆盖范围（布局观感检查足够；字形无需真渲）。
            let rect = egui::Rect::from_min_size(t.pos, t.galley.size());
            img.fill_rect(rect, egui::Color32::from_rgba_premultiplied(150, 150, 158, 70), clip);
        }
        Shape::Mesh(mesh) => {
            let tris = &mesh.indices;
            for tri in tris.chunks(3) {
                let (v0, v1, v2) = (&mesh.vertices[tri[0] as usize], &mesh.vertices[tri[1] as usize], &mesh.vertices[tri[2] as usize]);
                img.tri(v0.pos, v1.pos, v2.pos, v0.color, clip);
            }
        }
    }
}

fn rasterize_output(output: &egui::FullOutput, w: usize, h: usize) -> RasterImg {
    let mut img = RasterImg { w, h, px: vec![[24, 24, 28]; w * h] };
    for clipped in &output.shapes {
        paint_shape(&clipped.shape, &mut img, &clipped.clip_rect);
    }
    img
}

fn write_png(path: &str, img: &RasterImg) -> std::io::Result<()> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 { crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 }; }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&[tag.as_slice(), data].concat()).to_be_bytes());
    }
    let mut raw = Vec::with_capacity(img.h * (img.w * 3 + 1));
    for row in img.px.chunks(img.w) {
        raw.push(0u8); // filter: None
        for p in row { raw.extend_from_slice(p); }
    }
    // zlib wrapper + stored deflate blocks
    let mut idat = vec![0x78u8, 0x01u8];
    let mut i = 0usize;
    while i < raw.len() {
        let n = (raw.len() - i).min(65535);
        let last = if i + n >= raw.len() { 1u8 } else { 0u8 };
        idat.extend_from_slice(&[last, (n & 0xff) as u8, ((n >> 8) & 0xff) as u8, (!(n & 0xff) & 0xff) as u8, (!((n >> 8) & 0xff) & 0xff) as u8]);
        idat.extend_from_slice(&raw[i..i + n]);
        i += n;
    }
    let (mut a, mut b): (u32, u32) = (1, 0);
    for &byte in &raw { a = (a + byte as u32) % 65521; b = (b + a) % 65521; }
    idat.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(img.w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(img.h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bit, RGB
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &idat);
    chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}
