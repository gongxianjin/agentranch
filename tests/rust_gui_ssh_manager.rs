#![cfg(feature="gui")]
#[path="../src/desktop/mod.rs"]
mod desktop;
use agentranch::{config::Mode,core::service::ServiceOptions};
use eframe::egui;

// The real-mode onboarding form must render both sections without starting SSH.
#[test]
fn real_manager_renders_worker_onboarding_without_starting_ssh() {
    let root=tempfile::tempdir().unwrap();
    let context=egui::Context::default();
    let mut app=desktop::Workbench::new(ServiceOptions{mode:Mode::Real,state_dir:root.path().join("ui"),worker_exe:"unused.exe".into(),gateway_key:None,gateway_model_token:None,remote_sessions:None},&context).unwrap();
    app.reprepare_for_test(); // Real form is now inside the explicit settings modal.
    for _ in 0..3 {
        let mut warm=context.run_ui(egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1100.,1400.))),..Default::default()},|ui|{
            egui::CentralPanel::default().show(ui,|ui|app.show(ui));
        }); warm.textures_delta.clear();
    }
    // The settings wizard shows one section per page: walk every page and
    // collect what the user can actually see without mixing sections.
    fn output_text(output:&egui::FullOutput)->String {
        fn text(shape:&egui::epaint::Shape,result:&mut String) {
            match shape {
                egui::epaint::Shape::Text(value)=>{result.push_str(&value.galley.job.text);result.push('\n');}
                egui::epaint::Shape::Vec(values)=>for value in values{text(value,result);},
                _=>{},
            }
        }
        let mut rendered=String::new();
        for shape in &output.shapes{text(&shape.shape,&mut rendered);}
        rendered
    }
    fn label_center(shape:&egui::epaint::Shape,label:&str)->Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(value) if value.galley.job.text==label => Some(value.pos + value.galley.size()/2.),
            egui::epaint::Shape::Vec(values)=>values.iter().find_map(|value|label_center(value,label)),
            _=>None,
        }
    }
    let screen=egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1100.,1400.));
    let mut page_text=String::new();
    for _ in 0..4 {
        let mut output=context.run_ui(egui::RawInput{screen_rect:Some(screen),..Default::default()},|ui|{
            egui::CentralPanel::default().show(ui,|ui|app.show(ui));
        });
        output.textures_delta.clear();
        page_text.push_str(&output_text(&output));
        let Some(center)=output.shapes.iter().find_map(|shape|label_center(&shape.shape,"下一步")) else { break };
        for pressed in [true,false] {
            context.run_ui(egui::RawInput{screen_rect:Some(screen),events:vec![
                egui::Event::PointerMoved(center),
                egui::Event::PointerButton{pos:center,button:egui::PointerButton::Primary,pressed,modifiers:Default::default()},
            ],..Default::default()},|ui|{
                egui::CentralPanel::default().show(ui,|ui|app.show(ui));
            }).textures_delta.clear();
        }
    }
    for label in [
        "模型配置",
        "模型服务地址",
        "API key",
        "默认模型",
        "Worker 配置机",
        "＋ 添加 Worker",
    ] {
        assert!(page_text.contains(label), "onboarding field missing ({label}): {page_text}");
    }
    assert!(page_text.contains("自动准备并连接 Worker"), "onboarding action missing: {page_text}");
    assert!(app.snapshot().gateways.is_empty());
    assert!(app.snapshot().runs.is_empty());
}
