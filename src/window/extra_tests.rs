#[test]
fn extra_windows_show_their_own_space() {
    in_own_process("extra_windows");
}

#[gpui::test]
fn extra_windows(app_cx: &mut gpui::TestAppContext) {
    use serde_json::json;
    if !running_alone("extra_windows") { return; }

    let (view, cx) = open_window(app_cx, "probe", "export default () => null;", json!({
        "id": "root", "type": "column", "titlebar": "none",
        "children": [{ "id": "body", "type": "block", "content": { "tab": "active" } }]
    }));
    view.update_in(cx, |this, window, cx| {
        this.model.add_space("a", "a", "/", super::Tab::new("a1", "", "pa1", "term-a1"));
        this.model.add_space("b", "b", "/", super::Tab::new("b1", "", "pb1", "term-b1"));
        this.model.add_tab_unselected("b", super::Tab::new("b2", "", "pb2", "term-b2"));
        this.model.add_space("c", "c", "/", super::Tab::new("c1", "", "pc1", "term-c1"));
        this.model.active = Some("b".into());
        this.documents.entry(String::new()).or_default().available = true;
        this.sync(window, cx);
    });

    // The shown space opens in a window of its own; the main window moves on.
    let reply = view.update_in(cx, |this, window, cx| this.run_as("window.new", json!({ "space": "b" }), false, window, cx));
    assert_eq!(reply, json!({ "window": "w2", "space": "b" }));
    cx.run_until_parked();
    let extra = view.read_with(cx, |this, _| {
        assert_eq!(this.model.active.as_deref(), Some("c"));
        assert_eq!(this.window_of_space("b").as_deref(), Some("w2"));
        // Its terminals stay attached and shown (drawn by the other window).
        assert!(this.terms.contains_key("pb1"));
        assert!(this.visible().0.iter().any(|(id, _)| id == "pb1"));
        this.extras.list[0].handle.expect("the window opened")
    });
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(crate::mods::app_dir().join("windows.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["id"], "w2");
    assert_eq!(saved[0]["space"], "b");
    let status = view.update_in(cx, |this, window, cx| this.control(json!({ "status": true }), window, cx));
    assert_eq!(status["windows"], json!([{ "window": "w2", "space": "b", "tab": "b1" }]));

    // Keys there act on its space: the next tab is b's, the main window keeps c.
    let mut extra_cx = gpui::VisualTestContext::from_window(extra.into(), app_cx);

    // Herdr is in front when any of its windows is, asked from either one: an extra window's
    // commands run in the main window with the extra's Window.
    let main = view.read_with(&extra_cx, |this, _| this.extras.main.unwrap());
    let in_front_from_extra = |cx: &mut gpui::VisualTestContext| extra.update(cx, |_, window, cx| view.update(cx, |this, cx| this.herdr_in_front(window, cx))).unwrap();
    let in_front_from_main = |cx: &mut gpui::VisualTestContext| main.update(cx, |this, window, cx| this.herdr_in_front(window, cx)).unwrap();
    extra.update(&mut extra_cx, |_, window, _| window.activate_window()).unwrap();
    extra_cx.run_until_parked();
    assert!(in_front_from_main(&mut extra_cx) && in_front_from_extra(&mut extra_cx));
    extra_cx.deactivate_window();
    assert!(!in_front_from_main(&mut extra_cx) && !in_front_from_extra(&mut extra_cx));
    main.update(&mut extra_cx, |_, window, _| window.activate_window()).unwrap();
    extra_cx.run_until_parked();
    assert!(in_front_from_extra(&mut extra_cx), "the main window in front counts from an extra window");
    assert!(in_front_from_main(&mut extra_cx));
    extra.update(&mut extra_cx, |this, window, cx| this.forward("tab.next", json!({}), window, cx)).unwrap();
    view.read_with(&extra_cx, |this, _| {
        assert_eq!(this.model.space("b").unwrap().active.as_deref(), Some("b2"));
        assert_eq!(this.model.active.as_deref(), Some("c"));
    });

    // A command there leaves the main window's project alone, even while it runs.
    main.update(&mut extra_cx, |this, window, cx| {
        this.track_projects(window, cx, false);
        assert_eq!(this.projects.space.as_deref(), Some("c"));
        assert!(this.act_for("w2", "space.select", json!({ "id": "b" }), window, cx));
        assert_eq!(this.model.active.as_deref(), Some("b"));
        this.track_projects(window, cx, false);
        assert_eq!(this.projects.space.as_deref(), Some("c"));
        this.done_acting(window, cx);
        assert_eq!(this.model.active.as_deref(), Some("c"));
    }).unwrap();

    // Its space.next skips the main window's space; then selecting the main
    // window's space from there swaps the two.
    extra.update(&mut extra_cx, |this, window, cx| this.forward("space.next", json!({}), window, cx)).unwrap();
    view.read_with(&extra_cx, |this, _| {
        assert_eq!(this.window_of_space("a").as_deref(), Some("w2"));
        assert_eq!(this.model.active.as_deref(), Some("c"));
    });
    extra.update(&mut extra_cx, |this, window, cx| this.forward("space.select", json!({ "id": "c" }), window, cx)).unwrap();
    view.read_with(&extra_cx, |this, _| {
        assert_eq!(this.window_of_space("c").as_deref(), Some("w2"));
        assert_eq!(this.model.active.as_deref(), Some("a"));
    });

    // The main window selecting that space brings the other window forward instead.
    let mut main_cx = gpui::VisualTestContext::from_window(view.read_with(&extra_cx, |this, _| this.extras.main.unwrap()).into(), app_cx);
    view.update_in(&mut main_cx, |this, window, cx| {
        this.run_as("space.select", json!({ "id": "c" }), false, window, cx);
        assert_eq!(this.model.active.as_deref(), Some("a"));
        // And its space.next passes over it.
        this.run_as("space.next", json!({}), false, window, cx);
        assert_eq!(this.model.active.as_deref(), Some("b"));
        let world = this.world();
        let c = world["spaces"].as_array().unwrap().iter().find(|s| s["id"] == "c").unwrap();
        assert_eq!(c["window"], "w2");
    });

    // Closing it hands the space back; the window list is empty again.
    let reply = view.update_in(&mut main_cx, |this, window, cx| this.run_as("window.close", json!({ "window": "w2" }), false, window, cx));
    assert_eq!(reply, json!({ "ok": true }));
    main_cx.run_until_parked();
    view.read_with(&main_cx, |this, _| {
        assert!(this.window_of_space("c").is_none());
        assert!(this.extras.list.is_empty());
    });
    assert!(!crate::mods::app_dir().join("windows.json").exists());
    // Only that window closed: the main one still runs commands.
    assert_eq!(app_cx.update(|cx| cx.windows().len()), 1);
    let reply = view.update_in(&mut main_cx, |this, window, cx| this.run_as("space.select", json!({ "id": "c" }), false, window, cx));
    assert_eq!(reply, json!({ "ok": true }));
}

#[test]
fn a_waiting_mod_opens_from_an_extra_window() {
    in_own_process("extra_window_waiting_mod");
}

#[gpui::test]
fn extra_window_waiting_mod(app_cx: &mut gpui::TestAppContext) {
    use super::{Content, Node, Tab};
    use serde_json::json;
    if !running_alone("extra_window_waiting_mod") { return; }
    // It notes the size of the window it loads in.
    let probe = r#"
        import { View, div } from "gpui-kit";
        import { setShared } from "herdr";
        export default class Probe extends View {
            init() { setShared("probe.width", window.viewport_size().width); }
            render() { return div(); }
        }"#;
    let (view, cx) = open_window(app_cx, "probe", probe, json!({
        "id": "root", "type": "column", "titlebar": "none",
        "children": [{ "id": "body", "type": "block", "content": { "tab": "active" } }]
    }));
    let mut theirs = crate::model::Model::default();
    theirs.add_space("s", "", "/work", Tab::with_pane("t", "", Node::block("own", Content::Mod { name: "probe".into(), props: json!({ "a": 1 }) })));
    let document = crate::mirror::Document::capture(&theirs, None);
    view.update_in(cx, |this, window, cx| {
        this.model.add_space("a", "a", "/", Tab::new("a1", "", "pa1", "term-a1"));
        for machine in ["", "vps"] {
            this.documents.entry(machine.into()).or_default().available = true;
        }
        document.replace(&mut this.model, Some("vps"));
        this.model.active = Some("vps/s".into());
        this.sync(window, cx);
        let reply = this.run_as("window.new", json!({ "space": "vps/s" }), false, window, cx);
        assert_eq!(reply["space"], "vps/s", "{reply}");
    });
    cx.run_until_parked();
    let extra = view.read_with(cx, |this, _| {
        assert!(!this.copies.contains_key("vps/own"));
        this.extras.list[0].handle.unwrap()
    });
    let mut extra_cx = gpui::VisualTestContext::from_window(extra.into(), app_cx);
    extra_cx.simulate_resize(gpui::size(gpui::px(640.0), gpui::px(480.0)));
    let main = view.read_with(&extra_cx, |this, _| this.extras.main.unwrap());
    let width = main.update(&mut extra_cx, |_, window, _| f32::from(window.viewport_size().width)).unwrap();
    assert_ne!(width, 640.0);
    extra_cx.update(|window, cx| window.draw(cx).clear(cx));
    for y in 0..200 {
        extra_cx.simulate_click(gpui::point(gpui::px(30.0), gpui::px(y as f32)), Default::default());
    }
    extra_cx.run_until_parked();
    view.read_with(&extra_cx, |this, _| {
        assert!(this.copies.contains_key("vps/own"), "opened with its button");
        assert_eq!(this.copies["vps/own"].error, None);
        assert_eq!(crate::mods::shared("probe.width").unwrap().as_f64(), Some(f64::from(width)), "it loads in the main window");
        assert_eq!(this.model.active.as_deref(), Some("a"), "the main window keeps its space");
    });
}

#[test]
fn saved_extra_windows_open_again() {
    in_own_process("extra_windows_restore");
}

#[gpui::test]
fn extra_windows_restore(app_cx: &mut gpui::TestAppContext) {
    use serde_json::json;
    if !running_alone("extra_windows_restore") { return; }
    std::fs::create_dir_all(crate::mods::app_dir()).unwrap();
    std::fs::write(crate::mods::app_dir().join("windows.json"), json!([
        { "id": "w2", "space": "b" },
        { "id": "w3", "space": "gone" },
        { "id": "w4", "space": "far/s1" },
    ]).to_string()).unwrap();
    let (view, cx) = open_window(app_cx, "probe", "export default () => null;", json!({
        "id": "root", "type": "column", "titlebar": "none",
        "children": [{ "id": "body", "type": "block", "content": { "tab": "active" } }]
    }));
    view.update_in(cx, |this, window, cx| {
        this.model.add_space("a", "a", "/", super::Tab::new("a1", "", "pa1", "term-a1"));
        this.model.add_space("b", "b", "/", super::Tab::new("b1", "", "pb1", "term-b1"));
        this.model.active = Some("b".into());
        this.documents.entry(String::new()).or_default().available = true;
        this.sync(window, cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |this, _| {
        assert_eq!(this.window_of_space("b").as_deref(), Some("w2"));
        assert!(this.extras.list[0].handle.is_some());
        assert_eq!(this.model.active.as_deref(), Some("a"));
        // Another machine's space waits for that machine; a gone one is dropped.
        assert_eq!(this.extras.waiting.len(), 1);
    });
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(crate::mods::app_dir().join("windows.json")).unwrap()).unwrap();
    let ids: Vec<&str> = saved.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["w2", "w4"]);
}

#[test]
fn a_new_window_with_a_new_space_starts_its_terminal_off_the_ui_thread() {
    in_own_process("extra_window_new_space");
}

/// `window.new` without a space makes one as space.new does (its terminal starting
/// off the UI thread), then opens it in a window of its own and answers {window, space}.
#[gpui::test]
fn extra_window_new_space(app_cx: &mut gpui::TestAppContext) {
    use serde_json::json;
    if !running_alone("extra_window_new_space") { return; }
    let (view, cx) = open_window(app_cx, "probe", "export default () => null;", json!({
        "id": "root", "type": "column", "titlebar": "none",
        "children": [{ "id": "body", "type": "block", "content": { "tab": "active" } }]
    }));
    let core = crate::hc::with_test_rpc(|request| {
        if request["method"] != "terminal.run" { return Some(Ok(json!({}))); }
        Some(Ok(json!({ "address": "term-new" })))
    });
    let reply = view.update_in(cx, |this, window, cx| {
        this.core = core;
        this.model.add_space("a", "a", "/", super::Tab::new("a1", "", "pa1", "term-a1"));
        this.documents.entry(String::new()).or_default().available = true;
        this.sync(window, cx);
        let (reply, result) = std::sync::mpsc::channel();
        this.handle(super::Request::Control { cmd: json!({ "do": "window.new", "args": { "name": "fresh" } }), reply }, window, cx);
        assert!(matches!(result.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)), "the window doesn't wait for the core");
        result
    });
    cx.run_until_parked();
    let reply = reply.try_recv().unwrap();
    let space = reply["space"].as_str().unwrap().to_owned();
    assert_eq!(reply, json!({ "window": "w2", "space": space }));
    view.read_with(cx, |this, _| {
        assert_eq!(this.model.space(&space).unwrap().name, "fresh");
        assert_eq!(this.model.active.as_deref(), Some("a"), "the main window keeps its space");
        assert_eq!(this.window_of_space(&space).as_deref(), Some("w2"));
        assert_eq!(this.model.pane_of("term-new").and_then(|p| this.model.space_of(&p).map(|s| s.id.clone())), Some(space.clone()));
    });
}
