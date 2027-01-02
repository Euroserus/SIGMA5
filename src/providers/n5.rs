//! N5 (the owner's project mission control): jump to a project, leave it a
//! message, and see what needs you. Rows only exist while N5's status file
//! does (see `crate::n5`); nothing is listed when browsing.

use super::{Action, Icon, Item, Provider, SearchCtx};
use crate::n5::{self, Op, Parsed, Project, View};

/// A flag.
const GLYPH: char = '\u{E7C1}';

pub const KEY_WAITING: &str = "n5:waiting";
pub const KEY_ASSISTANT: &str = "n5:assistant";

/// Keys of rows worth remembering in history (opening a project, etc.).
pub fn remembers(key: &str) -> bool {
    key.starts_with("n5:project:") || key == KEY_WAITING || key == KEY_ASSISTANT
}

#[derive(Default)]
pub struct N5Provider {
    view: Option<View>,
    now: i64,
}

impl N5Provider {
    /// The latest status (None when there is no file or the module is off).
    pub fn set_view(&mut self, view: Option<&View>, now: i64) {
        self.view = view.cloned();
        self.now = now;
    }

    /// The rows for a query starting with "n5", if it is one.
    pub fn query_rows(&self, raw: &str) -> Option<Vec<Item>> {
        rows_for(self.view.as_ref()?, raw, self.now, &|p| std::path::Path::new(p).is_dir())
    }
}

fn row(key: String, title: String, subtitle: String, accessory: &str, glyph: char, op: Op, dim: bool) -> Item {
    Item { key, title, subtitle, accessory: accessory.into(), icon: Icon::Glyph(glyph), action: Action::N5 { op, dim }, score: 0 }
}

fn silenced(p: &Project, now: i64) -> bool {
    p.silenced_until.is_some_and(|t| t > now)
}

fn project_key(p: &Project) -> String {
    format!("n5:project:{}", p.id)
}

/// A project found by name anywhere in the launcher.
fn project_item(p: &Project, v: &View, now: i64) -> Item {
    let sub = [p.call.map(|c| c.label()), p.headline.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    row(project_key(p), p.name.clone(), sub, "N5", GLYPH, Op::Project(p.id.clone()), v.closed || silenced(p, now))
}

/// A project on the "n5" page: its call (or "Silenced") on the right.
fn glance_item(p: &Project, v: &View, now: i64) -> Item {
    let waits = (p.waits > 0).then(|| format!("{} waiting", p.waits));
    let sub = [waits.as_deref(), p.headline.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let acc = if silenced(p, now) { "Silenced" } else { p.call.map_or("", |c| c.label()) };
    row(project_key(p), p.name.clone(), sub, acc, GLYPH, Op::Project(p.id.clone()), v.closed || silenced(p, now))
}

fn waiting_item(v: &View) -> Item {
    let n = v.status.needs_you;
    let sub = match (v.closed, n) {
        (true, _) => "N5 is closed".to_string(),
        (_, 0) => "Nothing needs you".into(),
        (_, 1) => "1 needs you".into(),
        (_, n) => format!("{n} need you"),
    };
    row(KEY_WAITING.into(), "What needs you".into(), sub, "N5", '\u{E7BA}', Op::Waiting, v.closed)
}

fn assistant_item(v: &View) -> Item {
    row(KEY_ASSISTANT.into(), "Your N5 Assistant".into(), String::new(), "N5", '\u{E99A}', Op::Assistant, v.closed)
}

/// What a newer N5 needs: Enter looks for a SIGMA5 update.
fn update_item() -> Item {
    Item {
        key: "n5:update".into(),
        title: "Update SIGMA5 to work with this version of N5".into(),
        subtitle: String::new(),
        accessory: "N5".into(),
        icon: Icon::Glyph('\u{E895}'),
        action: Action::Command(super::Command::CheckUpdates),
        score: 0,
    }
}

/// The rows for a query that starts with "n5" (None if it doesn't).
pub fn rows_for(v: &View, raw: &str, now: i64, folder_ok: &dyn Fn(&str) -> bool) -> Option<Vec<Item>> {
    let st = &*v.status;
    let parsed = n5::parse_query(raw, &st.projects)?;
    if !st.schema_ok {
        return Some(vec![update_item()]);
    }
    let by = |i: usize| &st.projects[i];
    Some(match parsed {
        Parsed::Glance(filter) if filter.is_empty() => {
            let mut rows = vec![waiting_item(v)];
            rows.extend(n5::glance_order(&st.projects).into_iter().map(|i| glance_item(by(i), v, now)));
            rows
        }
        Parsed::Glance(filter) => {
            let q = crate::fuzzy::Query::new(&filter);
            let mut hits: Vec<(i32, usize)> = n5::glance_order(&st.projects)
                .into_iter()
                .filter_map(|i| q.score(&by(i).name).max(q.score(&by(i).id).map(|s| s - 20)).map(|s| (s, i)))
                .collect();
            hits.sort_by_key(|&(s, _)| std::cmp::Reverse(s)); // stable: glance order breaks ties
            hits.into_iter().map(|(_, i)| glance_item(by(i), v, now)).collect()
        }
        Parsed::Message(cands, text) => cands
            .into_iter()
            .map(|i| {
                let p = by(i);
                let title = format!("Message {}: “{text}”", p.name);
                row(format!("n5:msg:{}", p.id), title, String::new(), "N5", '\u{E715}', Op::Message(p.id.clone(), text.clone()), false)
            })
            .collect(),
        Parsed::Desk(cands) => {
            let mut rows = Vec::new();
            for &i in &cands {
                let p = by(i);
                let title = if cands.len() > 1 { format!("Open desk: {}", p.name) } else { "Open desk".into() };
                rows.push(row(project_key(p), title, p.name.clone(), "N5", GLYPH, Op::Project(p.id.clone()), false));
            }
            if let [i] = cands[..] {
                let p = by(i);
                let https = |u: &Option<String>| u.clone().filter(|u| u.starts_with("https://"));
                let links = [
                    ("folder", "Open folder", '\u{E838}', p.folder.clone().filter(|f| folder_ok(f)).map(Op::Folder)),
                    ("site", "Open website", '\u{E774}', https(&p.site).map(Op::Link)),
                    ("github", "Open GitHub", '\u{E943}', https(&p.github).map(Op::Link)),
                ];
                for (kind, title, glyph, op) in links {
                    if let Some(op) = op {
                        let target = match &op {
                            Op::Folder(t) | Op::Link(t) => t.clone(),
                            _ => String::new(),
                        };
                        rows.push(row(format!("n5:{kind}:{}", p.id), title.into(), target, "N5", glyph, op, false));
                    }
                }
            }
            rows
        }
    })
}

impl Provider for N5Provider {
    fn id(&self) -> &'static str {
        "n5"
    }

    fn section(&self) -> &'static str {
        "N5"
    }

    fn search(&self, ctx: &SearchCtx, out: &mut Vec<Item>) {
        let Some(v) = &self.view else { return };
        let boost = |it: &Item, s: i32| Item { score: s + ctx.history.boost(&it.key), ..it.clone() };
        if !v.status.schema_ok {
            if let Some(s) = ctx.query.score("N5 update SIGMA5 to work with this version of N5") {
                out.push(boost(&update_item(), s - 40));
            }
            return;
        }
        for p in &v.status.projects {
            let s = ctx.query.score(&p.name).max(ctx.query.score(&p.id).map(|s| s - 20));
            if let Some(s) = s {
                out.push(boost(&project_item(p, v, self.now), s));
            }
        }
        let fixed = [(waiting_item(v), "What needs you N5 waiting approvals"), (assistant_item(v), "Your N5 Assistant")];
        for (it, words) in fixed {
            if let Some(s) = ctx.query.score(words).or_else(|| ctx.query.score(&it.title)) {
                out.push(boost(&it, s - 10));
            }
        }
    }

    fn browse(&self, _out: &mut Vec<Item>) {}

    fn lookup(&self, key: &str) -> Option<Item> {
        let v = self.view.as_ref().filter(|v| v.status.schema_ok)?;
        match key {
            KEY_WAITING => Some(waiting_item(v)),
            KEY_ASSISTANT => Some(assistant_item(v)),
            _ => {
                let id = key.strip_prefix("n5:project:")?;
                v.status.projects.iter().find(|p| p.id == id).map(|p| project_item(p, v, self.now))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::History;
    use crate::n5::{Call, Status};
    use std::sync::Arc;

    fn view(closed: bool, needs: u32) -> View {
        let mk = |id: &str, name: &str, desk: Option<i64>, call, waits| Project {
            id: id.into(),
            name: name.into(),
            desk,
            call,
            headline: Some(format!("{name} headline")),
            waits,
            ..Default::default()
        };
        let mut rocket = mk("rocket-engine", "Rocket Engine", Some(2), Some(Call::Go), 0);
        rocket.folder = Some("C:\\Work\\Rocket".into());
        rocket.site = Some("https://rocket.example".into());
        rocket.github = Some("http://insecure.example".into());
        let mut quiet = mk("wind-tunnel", "Wind Tunnel", Some(3), Some(Call::NoGo), 0);
        quiet.silenced_until = Some(5000);
        let status = Status {
            schema_ok: true,
            needs_you: needs,
            projects: vec![rocket, mk("lab-notes", "Lab Notes", Some(1), Some(Call::Hold), 0), quiet, mk("bench", "Bench Press", None, None, 3)],
            ..Default::default()
        };
        View { status: Arc::new(status), closed }
    }

    fn titles(rows: &[Item]) -> Vec<String> {
        rows.iter().map(|r| r.title.clone()).collect()
    }

    fn rows(v: &View, q: &str) -> Vec<Item> {
        rows_for(v, q, 1000, &|p| p == "C:\\Work\\Rocket").unwrap()
    }

    #[test]
    fn glance() {
        let r = rows(&view(false, 2), "n5");
        assert_eq!(titles(&r), ["What needs you", "Bench Press", "Lab Notes", "Rocket Engine", "Wind Tunnel"]);
        assert_eq!(r[0].subtitle, "2 need you");
        assert_eq!(r[1].subtitle, "3 waiting · Bench Press headline");
        assert_eq!((r[2].accessory.as_str(), r[3].accessory.as_str(), r[4].accessory.as_str()), ("Hold", "Go", "Silenced"));
        assert!(matches!(&r[4].action, Action::N5 { dim: true, .. }) && matches!(&r[3].action, Action::N5 { dim: false, .. }));
        assert_eq!(rows(&view(false, 1), "n5")[0].subtitle, "1 needs you");
        assert_eq!(rows(&view(false, 0), "N5  ")[0].subtitle, "Nothing needs you");
        let closed = rows(&view(true, 2), "n5");
        assert_eq!(closed[0].subtitle, "N5 is closed");
        assert!(closed.iter().all(|r| matches!(&r.action, Action::N5 { dim: true, .. })));
        assert_eq!(titles(&rows(&view(false, 0), "n5 tun")), ["Wind Tunnel"]);
        assert!(rows(&view(false, 0), "n5 zzz").is_empty());
        assert!(rows_for(&view(false, 0), "lab", 0, &|_| true).is_none());
    }

    #[test]
    fn message_rows() {
        let r = rows(&view(false, 0), "n5 lab notes fix the “icon”");
        assert_eq!(titles(&r), ["Message Lab Notes: “fix the “icon””"]);
        assert_eq!(r[0].action.verb(), "Draft in N5");
        assert!(matches!(&r[0].action, Action::N5 { op: Op::Message(id, t), .. } if id == "lab-notes" && t == "fix the “icon”"));
        // Ambiguous: a row per candidate.
        let mut v = view(false, 0);
        let mut s = (*v.status).clone();
        s.projects.push(Project { id: "lab-rig".into(), name: "Lab Rig".into(), ..Default::default() });
        v.status = Arc::new(s);
        assert_eq!(titles(&rows(&v, "n5 lab fix x")), ["Message Lab Notes: “fix x”", "Message Lab Rig: “fix x”"]);
        assert_eq!(titles(&rows(&v, "n5 labrig  fix   x ")), ["Message Lab Rig: “fix   x”"]);
    }

    #[test]
    fn desk_rows() {
        let r = rows(&view(false, 0), "n5 rocket engine");
        assert_eq!(titles(&r), ["Open desk", "Open folder", "Open website"], "an http GitHub link is dropped");
        let r = rows(&view(false, 0), "n5 rocket-engine");
        assert_eq!(titles(&r), ["Open desk", "Open folder", "Open website"]);
        let mut v = view(false, 0);
        let mut s = (*v.status).clone();
        s.projects[0].github = Some("https://github.com/x/rocket".into());
        v.status = Arc::new(s);
        let r = rows(&v, "n5 rocket engine");
        assert_eq!(titles(&r), ["Open desk", "Open folder", "Open website", "Open GitHub"]);
        assert!(matches!(&r[1].action, Action::N5 { op: Op::Folder(f), .. } if f == "C:\\Work\\Rocket"));
        assert_eq!(titles(&rows_for(&v, "n5 rocket engine", 0, &|_| false).unwrap()), ["Open desk", "Open website", "Open GitHub"], "missing folder dropped");
        assert_eq!(titles(&rows(&v, "n5 lab notes")), ["Open desk"]);
    }

    #[test]
    fn bad_schema_is_one_row() {
        let v = View { status: Arc::new(Status::default()), closed: false };
        for q in ["n5", "n5 lab", "n5 lab notes fix"] {
            assert_eq!(titles(&rows_for(&v, q, 0, &|_| true).unwrap()), ["Update SIGMA5 to work with this version of N5"]);
        }
    }

    fn search(p: &N5Provider, q: &str) -> Vec<Item> {
        let (query, history) = (crate::fuzzy::Query::new(q), History::empty());
        let mut out = Vec::new();
        p.search(&SearchCtx { query: &query, history: &history }, &mut out);
        out
    }

    #[test]
    fn root_search_and_lookup() {
        let mut p = N5Provider::default();
        assert!(search(&p, "rocket").is_empty(), "no file: nothing");
        assert!(p.lookup("n5:project:rocket-engine").is_none());
        p.set_view(Some(&view(false, 1)), 1000);
        let r = search(&p, "rocket");
        assert_eq!(titles(&r), ["Rocket Engine"]);
        assert_eq!((r[0].accessory.as_str(), r[0].subtitle.as_str()), ("N5", "Go · Rocket Engine headline"));
        assert_eq!(titles(&search(&p, "what needs")), ["What needs you"]);
        assert_eq!(titles(&search(&p, "assist")), ["Your N5 Assistant"]);
        assert!(search(&p, "zzzq").is_empty());
        let mut browse = Vec::new();
        p.browse(&mut browse);
        assert!(browse.is_empty(), "an empty query lists nothing");
        let it = p.lookup("n5:project:lab-notes").unwrap();
        assert_eq!((it.title.as_str(), it.key.as_str()), ("Lab Notes", "n5:project:lab-notes"));
        assert!(p.lookup(KEY_WAITING).is_some() && p.lookup(KEY_ASSISTANT).is_some());
        assert!(p.lookup("n5:project:gone").is_none() && p.lookup("app:x").is_none() && p.lookup("n5:msg:lab-notes").is_none());
        p.set_view(None, 0);
        assert!(search(&p, "rocket").is_empty() && p.lookup(KEY_WAITING).is_none());
        assert!(remembers("n5:project:x") && remembers(KEY_WAITING) && !remembers("n5:msg:x") && !remembers("n5:folder:x"));
    }
}
