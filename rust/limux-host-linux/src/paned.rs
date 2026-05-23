use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk::prelude::ToplevelExt;
use gtk::glib;
use gtk4 as gtk;
use libadwaita as adw;

use crate::layout_state::{self, LayoutNodeState};
use crate::shortcut_config::ResolvedShortcutConfig;
use crate::split_tree::{self, SplitTreeContainer};
use crate::window::{State, request_session_save};

const SPLIT_RATIO_STATE_KEY: &str = "limux-split-ratio-state";

pub(crate) fn begin_window_move_from_widget(
    widget: &impl IsA<gtk::Widget>,
    window: &adw::ApplicationWindow,
    device: &gtk::gdk::Device,
    button: i32,
    x: f64,
    y: f64,
    timestamp: u32,
) {
    let Some((surface_x, surface_y)) = widget.translate_coordinates(window, x, y) else {
        return;
    };
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(toplevel) = surface.dynamic_cast::<gtk::gdk::Toplevel>() else {
        return;
    };
    toplevel.begin_move(device, button, surface_x, surface_y, timestamp);
}

fn split_ratio_state(paned: &gtk::Paned) -> Option<Rc<RefCell<f64>>> {
    unsafe {
        paned
            .data::<Rc<RefCell<f64>>>(SPLIT_RATIO_STATE_KEY)
            .map(|ptr| ptr.as_ref().clone())
    }
}

pub(crate) fn update_split_ratio_state(paned: &gtk::Paned, ratio: f64) {
    let ratio = layout_state::clamp_split_ratio(ratio);
    if let Some(stored_ratio) = split_ratio_state(paned) {
        *stored_ratio.borrow_mut() = ratio;
    } else {
        unsafe {
            paned.set_data(SPLIT_RATIO_STATE_KEY, Rc::new(RefCell::new(ratio)));
        }
    }
}

pub(crate) fn build_workspace_root(
    state: &State,
    shortcuts: &Rc<ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    layout: &LayoutNodeState,
) -> (gtk::Widget, Rc<SplitTreeContainer>) {
    let tree_node = split_tree::build_split_node_from_layout(
        state,
        shortcuts,
        ws_id,
        working_directory,
        layout,
    );
    let container = SplitTreeContainer::new_from_tree(state, tree_node);
    let root = container.widget().clone().upcast::<gtk::Widget>();
    (root, container)
}

fn apply_ratio_value(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio: f64,
    applying: &Rc<Cell<bool>>,
) -> bool {
    let ratio = layout_state::clamp_split_ratio(ratio);
    let allocation = paned.allocation();
    let size = if orientation == gtk::Orientation::Horizontal {
        allocation.width()
    } else {
        allocation.height()
    };
    if size <= 0 {
        return false;
    }
    applying.set(true);
    paned.set_position(layout_state::split_position_from_ratio(ratio, size));
    update_split_ratio_state(paned, ratio);
    applying.set(false);
    true
}

pub(crate) fn apply_split_ratio_after_layout(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio_cell: Rc<RefCell<f64>>,
    applying: Rc<Cell<bool>>,
) {
    // Capture by value for the initial idle so early position_notify events
    // (which may corrupt the cell) don't affect it.
    let initial_ratio = *ratio_cell.borrow();

    let paned_for_idle = paned.clone();
    let applying_for_idle = applying.clone();
    glib::idle_add_local_once(move || {
        apply_ratio_value(
            &paned_for_idle,
            orientation,
            initial_ratio,
            &applying_for_idle,
        );
    });

    let paned_for_map = paned.clone();
    // Re-apply current ratio on every map event (workspace switches).
    paned.connect_map(move |_| {
        let ratio = *ratio_cell.borrow();
        apply_ratio_value(&paned_for_map, orientation, ratio, &applying);
    });
}

pub(crate) fn attach_split_position_persistence(state: &State, paned: &gtk::Paned) {
    update_split_ratio_state(paned, layout_state::DEFAULT_SPLIT_RATIO);
    let state = state.clone();
    paned.connect_position_notify(move |paned| {
        let allocation = paned.allocation();
        let size = if paned.orientation() == gtk::Orientation::Horizontal {
            allocation.width()
        } else {
            allocation.height()
        };
        let ratio = layout_state::snapshot_split_ratio(
            paned.position(),
            size,
            split_ratio_state(paned).map(|ratio| *ratio.borrow()),
        );
        update_split_ratio_state(paned, ratio);
        request_session_save(&state);
    });
}
