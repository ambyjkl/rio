//! A grid as it goes into the session holder's layout, and back.

use super::*;
use crate::sessions::layout::{Kind, Node, Tab};

impl<T: EventListener> ContextGrid<T> {
    /// The grid's splits and their sessions, or `None` if it has none.
    pub fn saved(&self) -> Option<Tab> {
        let root = self.saved_children(self.root_node);
        (!root.is_empty()).then(|| Tab {
            title: self.custom_title.clone(),
            color: self.custom_color,
            scale: self.scale,
            active: self.inner.get(&self.current).and_then(session_id),
            root,
        })
    }

    fn saved_children(&self, node: NodeId) -> Vec<Node> {
        let children = self.tree.children(node).unwrap_or_default();
        let nodes = children.into_iter();
        nodes.filter_map(|node| self.saved_node(node)).collect()
    }

    fn saved_node(&self, node: NodeId) -> Option<Node> {
        let style = self.tree.style(node).ok()?;
        let kind = if let Some(item) = self.inner.get(&node) {
            let dimension = &item.val.dimension;
            let zoomed = dimension.font_size != dimension.original_font_size;
            Kind::Pane {
                session: session_id(item)?,
                font_size: zoomed.then_some(dimension.font_size),
            }
        } else {
            let children = self.saved_children(node);
            if children.is_empty() {
                return None;
            }
            if is_row_direction(style.flex_direction) {
                Kind::Row(children)
            } else {
                Kind::Column(children)
            }
        };
        Some(Node {
            basis: style.flex_basis.into_option(),
            grow: style.flex_grow,
            shrink: style.flex_shrink,
            kind,
        })
    }

    /// The grid `tab` describes, or `None` if `open` opens none of its
    /// sessions. The terminals get their sizes from the grid.
    pub fn restored(
        tab: Tab,
        mut open: impl FnMut(u64, Option<f32>) -> Option<Context<T>>,
        scaled_margin: Margin,
        border_color: [f32; 4],
        border_active_color: [f32; 4],
        panel_config: rio_backend::config::layout::Panel,
    ) -> Option<Self> {
        let mut contexts = Vec::new();
        open_panes(&tab.root, &mut open, &mut contexts);
        let first = contexts.pop()?;

        let mut grid = Self::new(
            first,
            scaled_margin,
            border_color,
            border_active_color,
            panel_config,
        );
        let placed = grid.current;
        contexts.extend(grid.inner.remove(&placed).map(|item| item.val));
        grid.tree.remove(placed).ok()?;

        let rescale = if tab.scale > 0.0 {
            grid.scale / tab.scale
        } else {
            1.0
        };
        for node in &tab.root {
            grid.restore_node(node, grid.root_node, rescale, &mut contexts);
        }
        let active = grid.inner.iter();
        let active = active.map(|(node, item)| (*node, session_id(item)));
        let active =
            active.max_by_key(|(_, session)| session.is_some() && *session == tab.active);
        grid.current = active?.0;
        grid.root = Some(grid.current);
        grid.custom_title = tab.title;
        grid.custom_color = tab.color;
        grid.collapse_single_child_containers();
        grid.apply_taffy_layout(false);
        Some(grid)
    }

    fn restore_node(
        &mut self,
        node: &Node,
        parent: NodeId,
        rescale: f32,
        contexts: &mut Vec<Context<T>>,
    ) {
        let mut context = None;
        let (children, direction) = match &node.kind {
            Kind::Pane { session, .. } => {
                let mut sessions = contexts
                    .iter()
                    .map(|context| context.session.as_ref().map(|session| session.id()));
                let Some(index) = sessions.position(|id| id == Some(*session)) else {
                    return;
                };
                context = Some(contexts.swap_remove(index));
                (&[][..], taffy::FlexDirection::Row)
            }
            Kind::Row(children) => (&children[..], taffy::FlexDirection::Row),
            Kind::Column(children) => (&children[..], taffy::FlexDirection::Column),
        };
        let sized = Style {
            flex_basis: node
                .basis
                .map_or(taffy::Dimension::auto(), |basis| length(basis * rescale)),
            // The weights of a sized node are in pixels too, but only
            // matter relative to its siblings'.
            flex_grow: node.grow,
            flex_shrink: node.shrink,
            ..self.create_panel_style()
        };
        let style = if context.is_some() {
            sized
        } else {
            Style {
                display: Display::Flex,
                flex_direction: direction,
                flex_basis: sized.flex_basis,
                flex_grow: sized.flex_grow,
                flex_shrink: sized.flex_shrink,
                gap: geometry::Size {
                    width: length(self.panel_config.column_gap * self.scale),
                    height: length(self.panel_config.row_gap * self.scale),
                },
                ..Default::default()
            }
        };
        let Ok(id) = self.tree.new_leaf(style) else {
            return;
        };
        if self.tree.add_child(parent, id).is_err() {
            return;
        }
        if let Some(context) = context {
            let mut item = ContextGridItem::new(context);
            // Its terminal still has the size it had before.
            item.applied_grid = None;
            self.inner.insert(id, item);
        }
        for child in children {
            self.restore_node(child, id, rescale, contexts);
        }
        let empty = self.tree.children(id).is_ok_and(|nodes| nodes.is_empty());
        if empty && !self.inner.contains_key(&id) {
            let _ = self.tree.remove(id);
        }
    }
}

fn session_id<T: EventListener>(item: &ContextGridItem<T>) -> Option<u64> {
    item.val.session.as_ref().map(|session| session.id())
}

fn open_panes<T: EventListener>(
    nodes: &[Node],
    open: &mut impl FnMut(u64, Option<f32>) -> Option<Context<T>>,
    contexts: &mut Vec<Context<T>>,
) {
    for node in nodes {
        match &node.kind {
            Kind::Pane { session, font_size } => {
                contexts.extend(open(*session, *font_size));
            }
            Kind::Row(nodes) | Kind::Column(nodes) => open_panes(nodes, open, contexts),
        }
    }
}
