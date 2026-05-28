use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::layout_state::{self, LayoutNodeState, PaneState, SplitOrientation, SplitState};
use crate::pane;
use crate::paned::{
    apply_split_ratio_after_layout, attach_split_position_persistence, update_split_ratio_state,
};
use crate::window::State;

/// Source of truth for the split layout; widget tree is rebuilt from this on
/// every structural change.
pub(crate) enum SplitNode {
    Leaf {
        pane_widget: gtk::Widget,
    },
    Split {
        orientation: gtk::Orientation,
        /// Shared with the Paned's position_notify handler so resize drags
        /// update the data model directly.
        ratio: Rc<RefCell<f64>>,
        left: Box<SplitNode>,
        right: Box<SplitNode>,
    },
}

impl SplitNode {
    pub(crate) fn is_leaf(&self) -> bool {
        matches!(self, SplitNode::Leaf { .. })
    }

    pub(crate) fn replace(&mut self, target: &gtk::Widget, replacement: SplitNode) -> bool {
        match self {
            SplitNode::Leaf { pane_widget } => {
                if pane_widget == target {
                    *self = replacement;
                    true
                } else {
                    false
                }
            }
            SplitNode::Split { left, right, .. } => {
                if left.contains_pane(target) {
                    left.replace(target, replacement)
                } else {
                    right.replace(target, replacement)
                }
            }
        }
    }

    fn contains_pane(&self, target: &gtk::Widget) -> bool {
        match self {
            SplitNode::Leaf { pane_widget } => pane_widget == target,
            SplitNode::Split { left, right, .. } => {
                left.contains_pane(target) || right.contains_pane(target)
            }
        }
    }

    /// Find the leaf containing `target` and promote its sibling in place.
    pub(crate) fn remove(&mut self, target: &gtk::Widget) -> bool {
        match self {
            SplitNode::Leaf { .. } => false,
            SplitNode::Split { left, right, .. } => {
                if matches!(left.as_ref(), SplitNode::Leaf { pane_widget } if pane_widget == target)
                {
                    *self = std::mem::replace(
                        right.as_mut(),
                        SplitNode::Leaf {
                            pane_widget: target.clone(),
                        },
                    );
                    return true;
                }
                if matches!(right.as_ref(), SplitNode::Leaf { pane_widget } if pane_widget == target)
                {
                    *self = std::mem::replace(
                        left.as_mut(),
                        SplitNode::Leaf {
                            pane_widget: target.clone(),
                        },
                    );
                    return true;
                }
                left.remove(target) || right.remove(target)
            }
        }
    }

    pub(crate) fn snapshot(&self, working_directory: Option<&str>) -> LayoutNodeState {
        match self {
            SplitNode::Leaf { pane_widget } => pane::snapshot_pane_state(pane_widget)
                .map(LayoutNodeState::Pane)
                .unwrap_or_else(|| LayoutNodeState::Pane(PaneState::fallback(working_directory))),
            SplitNode::Split {
                orientation,
                ratio,
                left,
                right,
            } => LayoutNodeState::Split(SplitState {
                orientation: if *orientation == gtk::Orientation::Horizontal {
                    SplitOrientation::Horizontal
                } else {
                    SplitOrientation::Vertical
                },
                ratio: *ratio.borrow(),
                start: Box::new(left.snapshot(working_directory)),
                end: Box::new(right.snapshot(working_directory)),
            }),
        }
    }
}

/// Workspace split layout using Ghostty's atomic rebuild pattern: on structural
/// changes, tear down the widget tree and rebuild from `SplitNode` on the next
/// idle tick (the tick gap between unrealize and realize prevents GLArea breakage).
pub(crate) struct SplitTreeContainer {
    tree: RefCell<SplitNode>,
    bin: gtk::Box,
    rebuild_source: RefCell<Option<glib::SourceId>>,
    last_focused: RefCell<Option<gtk::Widget>>,
    state: State,
}

impl SplitTreeContainer {
    pub(crate) fn new(state: &State, initial_pane: gtk::Widget) -> Rc<Self> {
        let bin = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bin.set_hexpand(true);
        bin.set_vexpand(true);
        bin.append(&initial_pane);

        Rc::new(Self {
            tree: RefCell::new(SplitNode::Leaf {
                pane_widget: initial_pane,
            }),
            bin,
            rebuild_source: RefCell::new(None),
            last_focused: RefCell::new(None),
            state: state.clone(),
        })
    }

    /// Build a container from a pre-built tree (session restore). Initial widget
    /// tree is built synchronously — no async needed on first build.
    pub(crate) fn new_from_tree(state: &State, node: SplitNode) -> Rc<Self> {
        let bin = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bin.set_hexpand(true);
        bin.set_vexpand(true);

        let widget = build_widget_tree(&node, state);
        bin.append(&widget);

        Rc::new(Self {
            tree: RefCell::new(node),
            bin,
            rebuild_source: RefCell::new(None),
            last_focused: RefCell::new(None),
            state: state.clone(),
        })
    }

    pub(crate) fn widget(&self) -> &gtk::Box {
        &self.bin
    }

    pub(crate) fn tree(&self) -> std::cell::Ref<'_, SplitNode> {
        self.tree.borrow()
    }

    pub(crate) fn is_single_pane(&self) -> bool {
        self.tree.borrow().is_leaf()
    }

    /// Probe whether `target` has enough room to bisect along `orientation`
    /// before mutating the tree. Lets callers fail cleanly instead of
    /// producing zero-sized GL areas. Upstream `00d485a`.
    pub(crate) fn can_split(&self, target: &gtk::Widget, orientation: gtk::Orientation) -> bool {
        pane_has_room_to_split(target, orientation)
    }

    pub(crate) fn split(
        self: &Rc<Self>,
        target: &gtk::Widget,
        new_pane: gtk::Widget,
        orientation: gtk::Orientation,
        new_pane_first: bool,
        ratio: f64,
    ) -> bool {
        if !pane_has_room_to_split(target, orientation) {
            return false;
        }

        self.save_focus();
        *self.last_focused.borrow_mut() = Some(new_pane.clone());

        let shared_ratio = Rc::new(RefCell::new(layout_state::clamp_split_ratio(ratio)));
        let new_node = if new_pane_first {
            SplitNode::Split {
                orientation,
                ratio: shared_ratio,
                left: Box::new(SplitNode::Leaf {
                    pane_widget: new_pane,
                }),
                right: Box::new(SplitNode::Leaf {
                    pane_widget: target.clone(),
                }),
            }
        } else {
            SplitNode::Split {
                orientation,
                ratio: shared_ratio,
                left: Box::new(SplitNode::Leaf {
                    pane_widget: target.clone(),
                }),
                right: Box::new(SplitNode::Leaf {
                    pane_widget: new_pane,
                }),
            }
        };

        let replaced = {
            let mut tree = self.tree.borrow_mut();
            tree.replace(target, new_node)
        };

        if replaced {
            self.trigger_rebuild();
        }
        replaced
    }

    pub(crate) fn remove(self: &Rc<Self>, target: &gtk::Widget) -> bool {
        self.save_focus();

        let removed = {
            let mut tree = self.tree.borrow_mut();
            tree.remove(target)
        };

        if removed {
            self.trigger_rebuild();
        }
        removed
    }

    /// Tear down the old widget tree (cascades unrealize to GLAreas) and
    /// schedule rebuild on next idle tick — the tick gap is what prevents
    /// GLArea breakage.
    fn trigger_rebuild(self: &Rc<Self>) {
        if let Some(source) = self.rebuild_source.take() {
            source.remove();
        }

        while let Some(child) = self.bin.first_child() {
            self.bin.remove(&child);
        }

        self.schedule_rebuild();
    }

    fn schedule_rebuild(self: &Rc<Self>) {
        if self.rebuild_source.borrow().is_some() {
            return;
        }
        let container = Rc::clone(self);
        let source = glib::idle_add_local_once(move || {
            container.rebuild_source.replace(None);
            container.do_rebuild();
        });
        self.rebuild_source.replace(Some(source));
    }

    fn do_rebuild(self: &Rc<Self>) {
        // Pane widgets may still be parented to old (floating) Paneds; GTK4
        // requires unparenting before re-adding to a new container.
        let tree = self.tree.borrow();
        if tree_has_pane_parents(&tree) {
            detach_panes_from_old_tree(&tree);
            // The GTK4 unparent above can complete after a frame — retry
            // on the next idle so we don't append while parents linger.
            drop(tree);
            self.schedule_rebuild();
            return;
        }

        let widget = build_widget_tree(&tree, &self.state);
        self.bin.append(&widget);
        refresh_terminal_displays_after_rebuild(self.bin.upcast_ref());

        // Focus restore goes through the pane helper (panes wrap an inner
        // terminal/browser widget) with a plain grab_focus fallback.
        if let Some(focused) = self.last_focused.borrow().as_ref() {
            if !pane::focus_active_tab_in_pane(focused) {
                focused.grab_focus();
            }
        }
    }

    fn save_focus(&self) {
        let focus = self
            .bin
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok())
            .and_then(|w| gtk::prelude::GtkWindowExt::focus(&w));
        *self.last_focused.borrow_mut() = focus;
    }
}

impl Drop for SplitTreeContainer {
    fn drop(&mut self) {
        if let Some(source) = self.rebuild_source.take() {
            source.remove();
        }
    }
}

/// True if any leaf in the tree still has a live parent — i.e., GTK4
/// hasn't finished unparenting from the previous rebuild yet. `do_rebuild`
/// reschedules itself when this is true (upstream `00d485a`).
fn tree_has_pane_parents(node: &SplitNode) -> bool {
    match node {
        SplitNode::Leaf { pane_widget } => pane_widget.parent().is_some(),
        SplitNode::Split { left, right, .. } => {
            tree_has_pane_parents(left) || tree_has_pane_parents(right)
        }
    }
}

/// Detach panes from old (floating) Paneds left over from the previous widget
/// tree — GTK4 requires no parent before re-adding to a new container.
fn detach_panes_from_old_tree(node: &SplitNode) {
    match node {
        SplitNode::Leaf { pane_widget } => {
            if let Some(parent) = pane_widget.parent() {
                if let Some(paned) = parent.downcast_ref::<gtk::Paned>() {
                    if paned
                        .start_child()
                        .map(|c| c == *pane_widget)
                        .unwrap_or(false)
                    {
                        paned.set_start_child(gtk::Widget::NONE);
                    } else {
                        paned.set_end_child(gtk::Widget::NONE);
                    }
                }
            }
        }
        SplitNode::Split { left, right, .. } => {
            detach_panes_from_old_tree(left);
            detach_panes_from_old_tree(right);
        }
    }
}

fn build_widget_tree(node: &SplitNode, state: &State) -> gtk::Widget {
    match node {
        SplitNode::Leaf { pane_widget } => pane_widget.clone(),
        SplitNode::Split {
            orientation,
            ratio,
            left,
            right,
        } => {
            let paned = gtk::Paned::builder()
                .orientation(*orientation)
                .hexpand(true)
                .vexpand(true)
                .build();
            // GTK4 default: paned children may shrink below their min size,
            // collapsing GLArea panes to 0 px during layout. Disable shrink
            // and allow both sides to resize on parent growth (upstream
            // `00d485a`).
            paned.set_shrink_start_child(false);
            paned.set_shrink_end_child(false);
            paned.set_resize_start_child(true);
            paned.set_resize_end_child(true);

            let ratio_val = *ratio.borrow();
            update_split_ratio_state(&paned, ratio_val);
            attach_split_position_persistence(state, &paned);

            // Suppress position_notify during programmatic set_position (initial
            // layout, workspace re-map): the not-yet-stable pixel position would
            // otherwise corrupt the stored ratio.
            let applying = Rc::new(Cell::new(false));

            let shared_ratio = ratio.clone();
            let applying_for_notify = applying.clone();
            paned.connect_position_notify(move |paned| {
                if applying_for_notify.get() {
                    return;
                }
                let allocation = paned.allocation();
                let size = if paned.orientation() == gtk::Orientation::Horizontal {
                    allocation.width()
                } else {
                    allocation.height()
                };
                let new_ratio = layout_state::snapshot_split_ratio(
                    paned.position(),
                    size,
                    Some(*shared_ratio.borrow()),
                );
                *shared_ratio.borrow_mut() = layout_state::clamp_split_ratio(new_ratio);
            });

            let left_widget = build_widget_tree(left, state);
            let right_widget = build_widget_tree(right, state);
            paned.set_start_child(Some(&left_widget));
            paned.set_end_child(Some(&right_widget));

            apply_split_ratio_after_layout(&paned, *orientation, ratio.clone(), applying);

            paned.upcast()
        }
    }
}

fn pane_has_room_to_split(target: &gtk::Widget, orientation: gtk::Orientation) -> bool {
    let allocation = target.allocation();
    let size = if orientation == gtk::Orientation::Horizontal {
        allocation.width()
    } else {
        allocation.height()
    };
    // Pre-realization the allocation is zero — allow the split (the room
    // check re-fires after layout via the GLArea size guard).
    size <= 0 || split_extent_has_room(size, orientation)
}

fn minimum_split_extent(orientation: gtk::Orientation) -> i32 {
    if orientation == gtk::Orientation::Horizontal {
        pane::MIN_PANE_WIDTH
    } else {
        pane::MIN_PANE_HEIGHT
    }
}

fn split_extent_has_room(size: i32, orientation: gtk::Orientation) -> bool {
    size >= minimum_split_extent(orientation) * 2
}

/// Nudge every terminal under the rebuilt root to repaint at its current
/// allocation. Fires on three timelines because GTK4 settles layout
/// asynchronously: this idle tick, the next ~16 ms frame, and ~80 ms later
/// for slow paths. Upstream `00d485a`.
fn refresh_terminal_displays_after_rebuild(root: &gtk::Widget) {
    pane::refresh_terminal_displays_in_root(root);

    let idle_root = root.clone();
    glib::idle_add_local_once(move || {
        pane::refresh_terminal_displays_in_root(&idle_root);
    });

    let first_frame_root = root.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(16), move || {
        pane::refresh_terminal_displays_in_root(&first_frame_root);
    });

    let settled_root = root.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(80), move || {
        pane::refresh_terminal_displays_in_root(&settled_root);
    });
}

pub(crate) fn build_split_node_from_layout(
    state: &State,
    shortcuts: &Rc<crate::shortcut_config::ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    layout: &LayoutNodeState,
) -> SplitNode {
    match layout {
        LayoutNodeState::Pane(pane_state) => {
            let pane = crate::window::create_pane_for_workspace(
                state,
                shortcuts,
                ws_id,
                working_directory,
                Some(pane_state),
                false,
            );
            SplitNode::Leaf {
                pane_widget: pane.upcast(),
            }
        }
        LayoutNodeState::Split(split_state) => {
            let orientation = match split_state.orientation {
                SplitOrientation::Horizontal => gtk::Orientation::Horizontal,
                SplitOrientation::Vertical => gtk::Orientation::Vertical,
            };
            SplitNode::Split {
                orientation,
                ratio: Rc::new(RefCell::new(layout_state::clamp_split_ratio(
                    split_state.ratio,
                ))),
                left: Box::new(build_split_node_from_layout(
                    state,
                    shortcuts,
                    ws_id,
                    working_directory,
                    &split_state.start,
                )),
                right: Box::new(build_split_node_from_layout(
                    state,
                    shortcuts,
                    ws_id,
                    working_directory,
                    &split_state.end,
                )),
            }
        }
    }
}
