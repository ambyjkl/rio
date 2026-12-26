//! Which windows, tabs and splits the sessions are in. The holder keeps it
//! as a string: a Rio that can't read an older one still gets the
//! sessions, as tabs.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub windows: Vec<Window>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// In logical pixels; `None` for the default size.
    pub size: Option<(f64, f64)>,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub quake: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub active_tab: usize,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub color: Option<[f32; 4]>,
    /// The scale factor the sizes in `root` are at.
    pub scale: f32,
    /// The session with the focus.
    pub active: Option<u64>,
    pub root: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// The size a divider gave it; `None` for its share of the space.
    pub basis: Option<f32>,
    pub grow: f32,
    pub shrink: f32,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Kind {
    Pane {
        session: u64,
        /// `None` for the configured size.
        font_size: Option<f32>,
    },
    /// Side by side.
    Row(Vec<Node>),
    /// On top of each other.
    Column(Vec<Node>),
}

impl Tab {
    /// A tab of one session.
    pub fn of(session: u64) -> Self {
        let kind = Kind::Pane {
            session,
            font_size: None,
        };
        Self {
            scale: 1.0,
            active: Some(session),
            root: vec![Node {
                basis: None,
                grow: 1.0,
                shrink: 1.0,
                kind,
            }],
            ..Default::default()
        }
    }
}

/// Leave only the panes of sessions in `left`, taking them out of it.
fn prune(nodes: &mut Vec<Node>, left: &mut HashSet<u64>) {
    nodes.retain_mut(|node| match &mut node.kind {
        Kind::Pane { session, .. } => left.remove(session),
        Kind::Row(nodes) | Kind::Column(nodes) => {
            prune(nodes, left);
            !nodes.is_empty()
        }
    });
}

/// The windows to open: those of `layouts` with the `sessions` that still
/// run, each once. Sessions in no layout become tabs of the first window.
pub fn windows(layouts: Vec<Layout>, sessions: &[u64]) -> Vec<Window> {
    let mut left: HashSet<u64> = sessions.iter().copied().collect();
    let mut windows = Vec::new();
    for mut window in layouts.into_iter().flat_map(|layout| layout.windows) {
        let mut before_active = 0;
        let mut index = 0;
        window.tabs.retain_mut(|tab| {
            prune(&mut tab.root, &mut left);
            let kept = !tab.root.is_empty();
            before_active += usize::from(kept && index < window.active_tab);
            index += 1;
            kept
        });
        if !window.tabs.is_empty() {
            window.active_tab = before_active.min(window.tabs.len() - 1);
            windows.push(window);
        }
    }

    let stray = sessions.iter().filter(|session| left.contains(session));
    let mut stray = stray.map(|session| Tab::of(*session)).peekable();
    if stray.peek().is_some() {
        match windows.iter_mut().find(|window| !window.quake) {
            Some(window) => window.tabs.extend(stray),
            None => windows.push(Window {
                tabs: stray.collect(),
                ..Default::default()
            }),
        }
    }
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(sessions: &[u64]) -> Tab {
        let panes = sessions.iter().flat_map(|id| Tab::of(*id).root).collect();
        let mut tab = Tab::of(0);
        tab.root[0].kind = Kind::Row(panes);
        tab
    }

    #[test]
    fn only_running_sessions_are_opened_and_each_once() {
        let window = Window {
            active_tab: 2,
            tabs: vec![Tab::of(1), split(&[2, 3]), Tab::of(4)],
            ..Default::default()
        };
        let layouts = vec![
            Layout {
                windows: vec![window],
            },
            Layout {
                windows: vec![Window {
                    tabs: vec![Tab::of(2)],
                    ..Default::default()
                }],
            },
        ];

        let windows = windows(layouts, &[2, 4, 5]);

        let expected = Window {
            active_tab: 1,
            tabs: vec![split(&[2]), Tab::of(4), Tab::of(5)],
            ..Default::default()
        };
        assert_eq!(windows, [expected]);
    }

    #[test]
    fn strays_do_not_go_to_the_quake_window() {
        let quake = Window {
            quake: true,
            tabs: vec![Tab::of(1)],
            ..Default::default()
        };
        let layouts = vec![Layout {
            windows: vec![quake.clone()],
        }];
        let strays = Window {
            tabs: vec![Tab::of(2)],
            ..Default::default()
        };
        assert_eq!(windows(layouts, &[1, 2]), [quake, strays]);
    }

    #[test]
    fn a_layout_survives_its_serialization() {
        let layout = Layout {
            windows: vec![Window {
                size: Some((800.0, 600.5)),
                tabs: vec![split(&[u64::MAX, 7])],
                ..Default::default()
            }],
        };
        let text = serde_json::to_string(&layout).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&text).unwrap(), layout);
    }
}
