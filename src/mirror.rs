//! Machine-owned layout documents and this screen's private view.
use crate::{
    layout::{Content, Kind, Node},
    model::{Agent, Model, Recent, Space, Tab},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Document {
    #[serde(default)]
    pub spaces: Vec<SharedSpace>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SharedSpace {
    id: String,
    name: String,
    folder: String,
    tabs: Vec<SharedTab>,
    /// Fields this build doesn't read, kept so a newer build's survive this one's write.
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SharedTab {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default = "empty_root")]
    root: Node,
    /// Fields this build doesn't read, kept so a newer build's survive this one's write.
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

fn empty_root() -> Node {
    Node::container("", crate::layout::Axis::Row, vec![])
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct View {
    active: Option<String>,
    spaces: BTreeMap<String, Option<String>>,
    tabs: BTreeMap<String, TabView>,
    recent: Vec<Recent>,
    attention: BTreeMap<String, Seen>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct TabView {
    focused: Option<String>,
    before: Vec<String>,
    zoomed: Option<String>,
    settled: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Seen {
    word: Option<String>,
    seen: bool,
}

pub fn qualify(id: &str, machine: Option<&str>) -> String {
    machine.map_or_else(|| id.to_owned(), |m| format!("{m}/{id}"))
}

pub fn local<'a>(id: &'a str, machine: Option<&str>) -> &'a str {
    machine.and_then(|m| id.strip_prefix(m).and_then(|s| s.strip_prefix('/'))).unwrap_or(id)
}

/// A terminal on a machine this computer can't place (`@<core id>/tN`): shown
/// as a note, never attached or closed, written back as it was read.
pub fn is_unplaced(address: &str) -> bool {
    address.starts_with('@')
}

/// The machine of an address in this app's terms: None for this computer.
fn machine_of(address: &str) -> Option<&str> {
    address.split_once('/').map(|(m, _)| m)
}

/// Who the machines are, for terminals of a mixed space (a pane on another
/// machine than its space's). Machine names are each computer's own aliases;
/// documents name another machine's terminal by its core id (`<id>/tN`), and
/// each reader maps that to its own name for it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peers {
    /// This core's id and name (`hello.core`).
    pub me: Option<String>,
    pub my_name: Option<String>,
    /// `machine.list`: (name, id, host).
    pub machines: Vec<(String, String, Option<String>)>,
}

impl Peers {
    pub fn from_core(hello: &serde_json::Value, machines: Option<&serde_json::Value>, keep: &Self) -> Self {
        let text = |v: &serde_json::Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let machines = match machines {
            Some(list) => {
                let mut now: Vec<(String, String, Option<String>)> = list["machines"].as_array().into_iter().flatten()
                    .filter_map(|m| Some((text(&m["name"])?, text(&m["id"])?, text(&m["host"]))))
                    .collect();
                // A machine that leaves the list (removed, renamed) keeps its id for this run:
                // its panes are still written by id, never by a name another computer may reuse.
                let gone: Vec<_> = keep.machines.iter().filter(|(n, id, _)| now.iter().all(|(m, i, _)| m != n && i != id)).cloned().collect();
                now.extend(gone);
                now
            }
            None => keep.machines.clone(),
        };
        Self { me: text(&hello["core"]["id"]), my_name: text(&hello["core"]["name"]), machines }
    }

    /// How documents name a machine (None: this computer): its core id; None while unknown.
    pub fn id_of(&self, machine: Option<&str>) -> Option<String> {
        match machine {
            None => self.me.clone(),
            Some(name) => self.machines.iter().find(|(n, _, _)| n == name).map(|(_, id, _)| id.clone()),
        }
    }

    /// This app's name for a machine a document names (Some(None): this computer),
    /// by id, then name, then a unique host, as `EventLines::live_for` does.
    fn name_of(&self, key: &str) -> Option<Option<String>> {
        // Ids first: they are the same on every computer; names and hosts only for
        // addresses written before the writer knew the id.
        if self.me.as_deref() == Some(key) {
            return Some(None);
        }
        if let Some((n, _, _)) = self.machines.iter().find(|(_, id, _)| id == key) {
            return Some(Some(n.clone()));
        }
        if let Some((n, _, _)) = self.machines.iter().find(|(n, _, _)| n == key) {
            return Some(Some(n.clone()));
        }
        if self.my_name.as_deref() == Some(key) {
            return Some(None);
        }
        let mut hosts = self.machines.iter().filter(|(_, _, h)| h.as_deref() == Some(key));
        match (hosts.next(), hosts.next()) {
            (Some((n, _, _)), None) => Some(Some(n.clone())),
            _ => None,
        }
    }

    /// A terminal address as the document of `home` stores it.
    pub fn write(&self, address: &str, home: Option<&str>) -> String {
        if let Some(unplaced) = address.strip_prefix('@') {
            return unplaced.to_owned();
        }
        let machine = machine_of(address);
        if machine == home {
            return local(address, home).to_owned();
        }
        // Without an id (never seen in a machine list this run), a name is the last
        // resort: readers accept it, though another computer may use it for another box.
        let key = self.id_of(machine).or_else(|| machine.map(str::to_owned).or_else(|| self.my_name.clone()));
        match key {
            Some(key) => format!("{key}/{}", local(address, machine)),
            None => address.to_owned(),
        }
    }

    /// A terminal address read from the document of `home`, in this app's terms.
    pub fn read(&self, stored: &str, home: Option<&str>) -> String {
        let Some((key, terminal)) = stored.split_once('/') else { return qualify(stored, home) };
        match self.name_of(key) {
            Some(name) => qualify(terminal, name.as_deref()),
            None => format!("@{stored}"),
        }
    }

    /// Places terminals that were unplaced when their document was read
    /// (startup reads the layout before the machine list). True when any moved.
    pub fn place(&self, model: &mut Model) -> bool {
        let mut changed = false;
        let fix = |t: &mut String, changed: &mut bool| {
            if let Some(stored) = t.strip_prefix('@') {
                let read = self.read(stored, None);
                if !is_unplaced(&read) {
                    *t = read;
                    *changed = true;
                }
            }
        };
        for tab in model.spaces.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            visit_terminals(&mut tab.root, &mut |t| fix(t, &mut changed));
        }
        changed
    }
}

fn visit_terminals(node: &mut Node, f: &mut impl FnMut(&mut String)) {
    if let Kind::Block { content: Content::Terminal { terminal } } = &mut node.kind {
        f(terminal);
    }
    for float in &mut node.floating {
        if let Content::Terminal { terminal } = &mut float.content {
            f(terminal);
        }
    }
    if let Some(children) = node.children_mut() {
        for child in children {
            visit_terminals(child, f);
        }
    }
}

/// Maps a tree's ids with `map`, and its terminal addresses with `terminal`
/// (they may name another machine than the document's).
fn map_node(node: &mut Node, map: &impl Fn(&str) -> String, terminal: &impl Fn(&str) -> String) {
    node.id = map(&node.id);
    match &mut node.kind {
        Kind::Block { content: Content::Terminal { terminal: t } } => *t = terminal(t),
        Kind::Stack { active: Some(active), .. } => *active = map(active),
        _ => {}
    }
    for float in &mut node.floating {
        float.id = map(&float.id);
        if let Content::Terminal { terminal: t } = &mut float.content {
            *t = terminal(t);
        }
    }
    if let Some(children) = node.children_mut() {
        for child in children {
            map_node(child, map, terminal);
        }
    }
}

impl Document {
    pub fn capture(model: &Model, machine: Option<&str>) -> Self {
        let map = |s: &str| local(s, machine).to_owned();
        let terminal = |s: &str| model.peers.write(s, machine);
        Self {
            spaces: model
                .spaces
                .iter()
                .filter(|s| s.machine.as_deref() == machine)
                .map(|s| SharedSpace {
                    id: map(&s.id),
                    name: s.name.clone(),
                    folder: s.folder.clone(),
                    tabs: s
                        .tabs
                        .iter()
                        .map(|t| {
                            let mut root = t.root.clone();
                            map_node(&mut root, &map, &terminal);
                            SharedTab { id: map(&t.id), name: t.name.clone(), root, rest: t.rest.clone() }
                        })
                        .collect(),
                    rest: s.rest.clone(),
                })
                .collect(),
        }
    }

    pub fn replace(&self, model: &mut Model, machine: Option<&str>) {
        let view = View::capture(model);
        let at = model.spaces.iter().position(|s| s.machine.as_deref() == machine).unwrap_or(model.spaces.len());
        model.spaces.retain(|s| s.machine.as_deref() != machine);
        let map = |s: &str| qualify(s, machine);
        let peers = model.peers.clone();
        let terminal = |s: &str| peers.read(s, machine);
        let spaces = self.spaces.iter().map(|s| Space {
            id: map(&s.id),
            name: s.name.clone(),
            folder: s.folder.clone(),
            machine: machine.map(str::to_owned),
            active: None,
            tabs: s
                .tabs
                .iter()
                .map(|t| {
                    let mut root = t.root.clone();
                    map_node(&mut root, &map, &terminal);
                    Tab { id: map(&t.id), name: t.name.clone(), root, focused: None, before: vec![], zoomed: None, settled: None, rest: t.rest.clone() }
                })
                .collect(),
            rest: s.rest.clone(),
        });
        model.spaces.splice(at..at, spaces);
        model.order_spaces();
        view.apply(model);
    }
}

impl View {
    pub fn capture(model: &Model) -> Self {
        Self {
            active: model.active.clone(),
            recent: model.recent.clone(),
            spaces: model.spaces.iter().map(|s| (s.id.clone(), s.active.clone())).collect(),
            tabs: model.tabs().map(|t| (t.id.clone(), TabView { focused: t.focused.clone(), before: t.before.clone(), zoomed: t.zoomed.clone(), settled: t.settled })).collect(),
            attention: model.agents.iter().map(|(a, s)| (a.clone(), Seen { word: s.word.clone(), seen: s.seen })).collect(),
        }
    }

    /// Restore saved choices when a machine's first document arrives, without
    /// resetting choices already made on other machines during startup.
    pub fn apply_machine(&self, model: &mut Model, machine: Option<&str>) {
        let mut merged = Self::capture(model);
        for space in model.spaces.iter().filter(|s| s.machine.as_deref() == machine) {
            if let Some(active) = self.spaces.get(&space.id) {
                merged.spaces.insert(space.id.clone(), active.clone());
            }
            for tab in &space.tabs {
                if let Some(view) = self.tabs.get(&tab.id) {
                    merged.tabs.insert(tab.id.clone(), view.clone());
                }
            }
            if self.active.as_deref() == Some(&space.id) {
                merged.active = self.active.clone();
            }
        }
        for (address, seen) in &self.attention {
            if address.split_once('/').map(|(m, _)| m) == machine {
                merged.attention.insert(address.clone(), seen.clone());
            }
        }
        if machine.is_none() {
            merged.recent = self.recent.clone();
        }
        merged.apply(model);
        for (address, seen) in &self.attention {
            if address.split_once('/').map(|(m, _)| m) == machine
                && let Some(agent) = model.agents.get_mut(address)
                && agent.word == seen.word
            {
                agent.seen = seen.seen;
            }
        }
    }

    pub fn preserve_unloaded(&mut self, saved: &Self, loaded: impl Fn(Option<&str>) -> bool) {
        let unloaded = |id: &str| !loaded(id.split_once('/').map(|(m, _)| m));
        self.spaces.extend(saved.spaces.iter().filter(|(id, _)| unloaded(id)).map(|(id, v)| (id.clone(), v.clone())));
        self.tabs.extend(saved.tabs.iter().filter(|(id, _)| unloaded(id)).map(|(id, v)| (id.clone(), v.clone())));
        self.attention.extend(saved.attention.iter().filter(|(id, _)| unloaded(id)).map(|(id, v)| (id.clone(), v.clone())));
    }

    pub fn apply(&self, model: &mut Model) {
        for s in &mut model.spaces {
            s.active = self.spaces.get(&s.id).cloned().flatten().filter(|id| s.tab(id).is_some()).or_else(|| s.tabs.first().map(|t| t.id.clone()));
            for t in &mut s.tabs {
                if let Some(v) = self.tabs.get(&t.id) {
                    t.focused = v.focused.clone().filter(|id| t.root.find(id).is_some());
                    t.zoomed = v.zoomed.as_ref().filter(|id| t.root.panes().len() >= 2 && t.root.find(id).is_some()).cloned();
                    t.before = v.before.iter().filter(|id| t.root.find(id).is_some()).cloned().collect();
                    t.settled = v.settled;
                }
                if t.focused.is_none() {
                    t.focused = t.root.panes().first().map(|n| n.id.clone());
                }
            }
        }
        model.active = self.active.clone().filter(|id| model.space(id).is_some()).or_else(|| model.spaces.first().map(|s| s.id.clone()));
        model.recent = self.recent.clone();
        for (a, s) in &self.attention {
            model.agents.entry(a.clone()).or_insert_with(|| Agent { word: s.word.clone(), seen: s.seen, ..Default::default() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Axis;
    fn model() -> Model {
        let mut m = Model::default();
        m.add_space("s", "work", "/work", Tab::new("t", "task", "p", "t1"));
        m
    }
    #[test]
    fn focus_zoom_and_settle_are_private() {
        let mut m = model();
        m.split("p", Axis::Row, "p2", "t2");
        let before = Document::capture(&m, None);
        assert!(m.toggle_zoom("p"));
        m.settle("t", 12);
        assert_eq!(before, Document::capture(&m, None));
        let view = View::capture(&m);
        let mut other = Model::default();
        before.replace(&mut other, None);
        assert_eq!(other.tab("t").unwrap().zoomed, None);
        view.apply(&mut other);
        assert_eq!(other.tab("t").unwrap().zoomed.as_deref(), Some("p"));
        assert_eq!(other.tab("t").unwrap().settled, Some(12));
    }
    #[test]
    fn a_single_pane_does_not_restore_zoom() {
        let mut m = model();
        m.split("p", Axis::Row, "p2", "t2");
        assert!(m.toggle_zoom("p"));
        let saved = View::capture(&m);

        Document::capture(&model(), None).replace(&mut m, None);
        assert_eq!(m.tab("t").unwrap().zoomed, None);

        saved.apply_machine(&mut m, None);
        assert_eq!(m.tab("t").unwrap().zoomed, None);
    }
    #[test]
    fn remote_roundtrip_qualifies_only_identity_not_mod_props() {
        let mut m = model();
        m.split_with("p", Axis::Row, Node::block("mod", Content::Mod { name: "test".into(), props: serde_json::json!({"terminal":"t1"}) }));
        let doc = Document::capture(&m, None);
        doc.replace(&mut m, Some("mac"));
        assert_eq!(m.address_of("mac/p").as_deref(), Some("mac/t1"));
        assert_eq!(doc, Document::capture(&m, Some("mac")));
        assert!(m.space("s").is_some());
        assert!(m.space("mac/s").is_some());
    }
    #[test]
    fn replacement_preserves_valid_view_and_falls_back_when_deleted() {
        let mut m = model();
        m.split("p", Axis::Row, "p2", "t2");
        let doc = Document::capture(&m, None);
        m.focus_pane("p");
        doc.replace(&mut m, None);
        assert_eq!(m.focused_pane().as_deref(), Some("p"));
        let mut other = model();
        other.remove_pane("p");
        Document::capture(&other, None).replace(&mut m, None);
        assert!(m.active_space().is_none());
    }
    #[test]
    fn late_remote_load_restores_only_that_machines_view() {
        let mut m = model();
        Document::capture(&m, None).replace(&mut m, Some("mac"));
        m.split("mac/p", Axis::Row, "mac/p2", "mac/t2");
        assert!(m.toggle_zoom("mac/p"));
        m.active = Some("mac/s".into());
        let saved = View::capture(&m);
        let doc = Document::capture(&m, Some("mac"));
        m.spaces.retain(|s| s.machine.is_none());
        m.active = Some("s".into());
        m.tab_mut("t").unwrap().settled = Some(42);
        doc.replace(&mut m, Some("mac"));
        saved.apply_machine(&mut m, Some("mac"));
        assert_eq!(m.tab("t").unwrap().settled, Some(42));
        assert_eq!(m.tab("mac/t").unwrap().zoomed.as_deref(), Some("mac/p"));
        assert_eq!(m.active.as_deref(), Some("mac/s"));
    }
    #[test]
    fn seen_attention_survives_a_screen_restart_but_not_a_new_word() {
        let mut m = model();
        m.set_word("t1", Some("done".into()), None, false);
        m.agents.get_mut("t1").unwrap().seen = false;
        let saved = View::capture(&m);
        m.agents.clear();
        saved.apply_machine(&mut m, None);
        assert!(!m.agents["t1"].seen);
        m.set_word("t1", Some("working".into()), None, false);
        saved.apply_machine(&mut m, None);
        assert!(m.agents["t1"].seen);
    }
    /// A newer build may add fields to a space or tab (#718's `floating`): this
    /// build writes them back as they were, so a mixed-version machine keeps them.
    #[test]
    fn unknown_space_and_tab_fields_survive_a_read_and_write() {
        let text = serde_json::json!({"spaces":[{"id":"s","name":"work","folder":"/w","color":"teal","tabs":[{"id":"t","name":"","root":
            {"id":"t","type":"row","children":[{"id":"p","type":"block","content":{"terminal":"t1"}}]},
            "floating":[{"pane":{"id":"q","type":"block","content":{"terminal":"t2"}},"rect":[0.2,0.2,0.6,0.6]}]}]}]});
        let read: Document = serde_json::from_value(text.clone()).unwrap();
        for machine in [None, Some("mac")] {
            let mut m = Model::default();
            read.replace(&mut m, machine);
            let id = |s: &str| qualify(s, machine);
            m.split(&id("p"), Axis::Row, &id("p2"), &id("t3"));
            let written = serde_json::to_value(Document::capture(&m, machine)).unwrap();
            assert_eq!(written["spaces"][0]["color"], "teal", "{machine:?}");
            assert_eq!(written["spaces"][0]["tabs"][0]["floating"], text["spaces"][0]["tabs"][0]["floating"], "{machine:?}");
        }
        // Read and written alone: the same document.
        let mut m = Model::default();
        read.replace(&mut m, None);
        assert_eq!(serde_json::to_value(Document::capture(&m, None)).unwrap(), text);
        assert!(!serde_json::to_string(&Document::capture(&model(), None)).unwrap().contains("rest"), "nothing extra: no field");
    }

    #[test]
    fn shared_fields_can_be_omitted() {
        let doc: Document = serde_json::from_value(serde_json::json!({"spaces":[{"id":"s","tabs":[{"id":"t"}]}]})).unwrap();
        assert_eq!(doc.spaces[0].name, "");
        assert_eq!(doc.spaces[0].folder, "");
        assert_eq!(doc.spaces[0].tabs[0].name, "");
        assert!(doc.spaces[0].tabs[0].root.children().is_empty());
        assert_eq!(serde_json::from_value::<Document>(serde_json::json!({})).unwrap(), Document::default());
    }
    #[test]
    fn machine_blocks_are_deterministic_and_moves_stay_inside_them() {
        let doc = Document::capture(&model(), None);
        let mut m = Model::default();
        doc.replace(&mut m, Some("z"));
        doc.replace(&mut m, Some("a"));
        doc.replace(&mut m, None);
        assert_eq!(m.spaces.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["s", "a/s", "z/s"]);
        m.add_space("s2", "", "", Tab::new("t2", "", "p2", "t2"));
        m.order_spaces();
        assert!(m.move_space("s", usize::MAX));
        assert_eq!(m.spaces.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["s2", "s", "a/s", "z/s"]);
        assert!(m.move_space("z/s", 1));
        assert_eq!(m.spaces.last().unwrap().id, "z/s");
        doc.replace(&mut m, Some("a"));
        assert_eq!(m.spaces.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["s2", "s", "a/s", "z/s"]);
    }
    fn with_peers(peers: Peers) -> Model {
        let mut m = Model::default();
        m.peers = peers;
        m
    }

    fn peers(me: &str, machines: &[(&str, &str)]) -> Peers {
        Peers {
            me: Some(me.into()),
            my_name: Some(format!("{me}-host")),
            machines: machines.iter().map(|(n, id)| (n.to_string(), id.to_string(), Some(format!("{n}.local")))).collect(),
        }
    }

    /// A tab on studio with a pane on studio and one on fourteen, saved in studio's
    /// document, as studio, fourteen and a third computer (air) read it.
    #[test]
    fn a_mixed_tab_reads_the_same_on_every_computer() {
        // Studio: its own terminal is bare, fourteen's is `laptop/…` (studio's name for it).
        let mut studio = model();
        studio.peers = peers("ID-STUDIO", &[("laptop", "ID-14")]);
        studio.split("p", Axis::Row, "p2", "laptop/t5");
        let doc = Document::capture(&studio, None);
        let text = serde_json::to_string(&doc).unwrap();
        assert!(text.contains(r#""terminal":"ID-14/t5""#), "another machine's terminal by core id: {text}");
        assert!(text.contains(r#""terminal":"t1""#), "the document's own terminal stays bare");

        // Fourteen reads studio's document as "studio": its own terminal is bare there.
        let mut fourteen = with_peers(peers("ID-14", &[("studio", "ID-STUDIO")]));
        doc.replace(&mut fourteen, Some("studio"));
        assert_eq!(fourteen.address_of("studio/p").as_deref(), Some("studio/t1"));
        assert_eq!(fourteen.address_of("studio/p2").as_deref(), Some("t5"));
        assert_eq!(Document::capture(&fourteen, Some("studio")), doc, "written back unchanged");

        // Air knows both, under its own names.
        let mut air = with_peers(peers("ID-AIR", &[("mini", "ID-STUDIO"), ("14", "ID-14")]));
        doc.replace(&mut air, Some("mini"));
        assert_eq!(air.address_of("mini/p2").as_deref(), Some("14/t5"));
        assert_eq!(Document::capture(&air, Some("mini")), doc);

        // Studio reads its own document back.
        let mut again = with_peers(studio.peers.clone());
        doc.replace(&mut again, None);
        assert_eq!(again.address_of("p2").as_deref(), Some("laptop/t5"));
    }

    #[test]
    fn a_terminal_mine_in_another_machines_space_is_named_by_my_core_id() {
        let mut m = with_peers(peers("ID-STUDIO", &[("laptop", "ID-14")]));
        Document::capture(&model(), None).replace(&mut m, Some("laptop"));
        m.split("laptop/p", Axis::Row, "laptop/p2", "t9");
        let doc = Document::capture(&m, Some("laptop"));
        let text = serde_json::to_string(&doc).unwrap();
        assert!(text.contains(r#""terminal":"ID-STUDIO/t9""#), "{text}");
        assert!(text.contains(r#""terminal":"t1""#), "laptop's own terminal is bare in its document");
        // Laptop's own window sees studio's terminal under its name for studio.
        let mut laptop = with_peers(peers("ID-14", &[("studio", "ID-STUDIO")]));
        doc.replace(&mut laptop, None);
        assert_eq!(laptop.address_of("p2").as_deref(), Some("studio/t9"));
    }

    #[test]
    fn an_unknown_machine_stays_unplaced_until_the_machine_list_names_it() {
        let mut studio = model();
        studio.peers = peers("ID-STUDIO", &[("laptop", "ID-14")]);
        studio.split("p", Axis::Row, "p2", "laptop/t5");
        let doc = Document::capture(&studio, None);
        // Startup reads the layout before the machine list.
        let mut fresh = with_peers(peers("ID-STUDIO", &[]));
        doc.replace(&mut fresh, None);
        let unplaced = fresh.address_of("p2").unwrap();
        assert_eq!(unplaced, "@ID-14/t5");
        assert!(is_unplaced(&unplaced));
        assert_eq!(Document::capture(&fresh, None), doc, "an unplaced terminal is written back as read");
        assert!(!fresh.peers.clone().place(&mut fresh), "still unknown");
        fresh.peers = studio.peers.clone();
        assert!(fresh.peers.clone().place(&mut fresh));
        assert_eq!(fresh.address_of("p2").as_deref(), Some("laptop/t5"));
        assert_eq!(Document::capture(&fresh, None), doc);
    }

    #[test]
    fn documents_without_mixed_tabs_are_unchanged_and_names_are_read_too() {
        // Single-machine documents read and write exactly as before.
        let mut m = model();
        m.peers = peers("ID-STUDIO", &[("laptop", "ID-14")]);
        let doc = Document::capture(&m, None);
        assert_eq!(doc, Document::capture(&model(), None));
        // Written before the writer knew the id: a machine name, also understood (by host too).
        let mut other = with_peers(peers("ID-STUDIO", &[("laptop", "ID-14")]));
        let named: Document = serde_json::from_value(serde_json::json!({"spaces":[{"id":"s","tabs":[{"id":"t","root":
            {"id":"t","type":"row","children":[
                {"id":"a","type":"block","content":{"terminal":"laptop/t5"}},
                {"id":"b","type":"block","content":{"terminal":"laptop.local/t6"}}]}}]}]})).unwrap();
        named.replace(&mut other, None);
        assert_eq!(other.address_of("a").as_deref(), Some("laptop/t5"));
        assert_eq!(other.address_of("b").as_deref(), Some("laptop/t6"));
    }

    #[test]
    fn peers_come_from_the_core_and_keep_the_machines_between_listings() {
        let hello = serde_json::json!({"core":{"id":"ID-STUDIO","name":"studio"}});
        let list = serde_json::json!({"machines":[{"name":"laptop","id":"ID-14","host":"fourteen"},{"name":"broken"}]});
        let p = Peers::from_core(&hello, Some(&list), &Peers::default());
        assert_eq!(p.me.as_deref(), Some("ID-STUDIO"));
        assert_eq!(p.machines, [("laptop".to_string(), "ID-14".to_string(), Some("fourteen".to_string()))]);
        assert_eq!(Peers::from_core(&hello, None, &p), p);
        assert_eq!(p.id_of(None).as_deref(), Some("ID-STUDIO"));
        assert_eq!(p.id_of(Some("laptop")).as_deref(), Some("ID-14"));
    }

    /// A machine leaving the list (removed, renamed) must not turn its panes into
    /// name-keyed addresses another computer could read as a different box.
    #[test]
    fn a_machine_that_leaves_the_list_keeps_its_id() {
        let hello = serde_json::json!({"core":{"id":"ID-STUDIO","name":"studio"}});
        let listed = Peers::from_core(&hello, Some(&serde_json::json!({"machines":[{"name":"laptop","id":"ID-14"}]})), &Peers::default());
        let mut m = model();
        m.peers = listed.clone();
        m.split("p", Axis::Row, "p2", "laptop/t5");
        let doc = Document::capture(&m, None);
        m.peers = Peers::from_core(&hello, Some(&serde_json::json!({"machines":[]})), &listed);
        assert_eq!(Document::capture(&m, None), doc, "still written by id, no rewrite");
        // Renamed: the id moves to the new name.
        let renamed = Peers::from_core(&hello, Some(&serde_json::json!({"machines":[{"name":"fourteen","id":"ID-14"}]})), &listed);
        assert_eq!(renamed.machines.len(), 1);
        assert_eq!(renamed.id_of(Some("laptop")), None);
        assert_eq!(renamed.read("ID-14/t5", None), "fourteen/t5");
    }

    #[test]
    fn ids_win_over_names_and_hosts() {
        // This computer's alias for a remote box equals another machine's id or this core's name.
        let p = Peers {
            me: Some("ID-ME".into()),
            my_name: Some("box".into()),
            machines: vec![("box".into(), "ID-BOX".into(), None), ("ID-OTHER".into(), "ID-X".into(), None), ("other".into(), "ID-OTHER".into(), None)],
        };
        assert_eq!(p.read("ID-OTHER/t1", None), "other/t1", "an id beats a name that happens to equal it");
        assert_eq!(p.read("ID-ME/t1", Some("box")), "t1");
        assert_eq!(p.read("box/t1", None), "box/t1", "a name: the machine called so here, before this core's own name");
        assert_eq!(p.read("nobody/t1", None), "@nobody/t1");
    }

    #[test]
    fn fresh_ids_are_not_a_per_screen_counter() {
        assert_ne!(Model::default().fresh_id("p"), Model::default().fresh_id("p"));
    }
}
