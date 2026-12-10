//! Peer multi-window tab hosting: tearing a document tab off into its own native window,
//! opening new files in any peer window, and dragging tabs between windows at an exact
//! insertion position.
//!
//! Every window shares one [`PdfCraftApp`] (one engine [`Session`](pdfcraft_engine::Session),
//! file watcher, undo/redo history and autosave), so moving a tab between windows keeps all
//! unsaved edits, form drafts, scroll position and zoom live without saving or reparsing.
//!
//! [`TabWindowId::MAIN`] is the root `eframe` window (`ViewportId::ROOT`). Detached peer
//! windows have non-zero IDs and are hosted through [`craft::ui::shell::DocumentWindow`].

use std::collections::BTreeSet;
use std::sync::Arc;

use craft::behavior::dock::Workspace;
use craft::host::target::WindowState;
use craft::ui::contract::{Props as _, ShowContainer as _, SizeLimits, Tracked};
use craft::ui::docking::PanelKey;
use craft::ui::runtime::windows::{WindowAction, WindowHost};
use craft::ui::shell::{DocumentWindow, ScreenMode};
use egui::{Pos2, Rect, Vec2, ViewportCommand, ViewportId};

use crate::PdfCraftApp;
use crate::panes::{Place, Split};
use crate::side_panels::{self, DockSpecs, PanelId};

/// Maximum number of detached peer windows allowed alongside the root window.
pub const MAX_PEER_WINDOWS: usize = 16;

/// Default size for a newly detached window when the source window's size is unknown or maximized.
const DEFAULT_DETACHED_SIZE: Vec2 = Vec2::new(1100.0, 800.0);

/// Offset from the top-left of a detached window so the pointer lands over its tab strip.
const DETACH_POINTER_OFFSET: Vec2 = Vec2::new(140.0, 18.0);

/// Vertical padding (in points) around another window's tab strip when checking whether a
/// cross-window tab drag is targeting it instead of tearing off into a new window.
const CROSS_WINDOW_STRIP_PAD: f32 = 8.0;

/// Identifies an application window that owns a strip of document tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabWindowId(pub u64);

impl TabWindowId {
    /// The root `eframe` window (`ViewportId::ROOT`).
    pub const MAIN: Self = Self(0);

    /// Whether this is the root application window.
    pub const fn is_main(self) -> bool {
        self.0 == 0
    }
}

/// A cross-window tab or window lifecycle action queued during a window's UI pass and
/// applied once all windows have finished swapping their per-window UI state back.
#[derive(Clone, Debug)]
pub(crate) enum PendingWindowOp {
    /// Detach a dragged tab into a brand-new peer window near `desktop_pointer`.
    Detach { view_key: u64, desktop_pointer: Option<Pos2>, source_window: TabWindowId },
    /// Move a tab into `target_window`'s `place` strip at strip index `to`.
    MoveToWindow { view_key: u64, target_window: TabWindowId, place: Place, to: usize },
    /// Request closing one window (with per-window unsaved-changes guard).
    CloseWindow(TabWindowId),
    /// Merge every other window's tabs into `into`.
    MergeAll { into: TabWindowId },
}

/// Per-window UI state owned by a detached peer window (`TabWindowId(n)`, `n >= 1`).
pub(crate) struct PeerWindow {
    pub(crate) id: TabWindowId,
    /// View key of the active tab in this window (`None` shows Home).
    pub(crate) active_key: Option<u64>,
    /// Split view state local to this window.
    pub(crate) split: Option<Split>,
    /// Which pane in this window was focused last.
    pub(crate) focus: Place,
    /// Per-window dock workspace (Tools, side panels, floating toolbar).
    pub(crate) dock: Arc<Workspace<PanelId>>,
    pub(crate) dock_specs: Tracked<DockSpecs>,
    pub(crate) dock_shown: Tracked<BTreeSet<PanelKey>>,
    /// Per-window screen mode.
    pub(crate) screen_mode: ScreenMode,
    pub(crate) screen_mode_before_full_screen: ScreenMode,
    /// Last OS window title sent for this window.
    pub(crate) title: String,
    /// Initial outer desktop rect passed to `DocumentWindow::first_placed` only until the OS
    /// viewport opens and reports its geometry. Cleared thereafter so OS moves, resizes,
    /// maximizes and restores are never overridden by `keep_placed`.
    pub(crate) initial_rect: Option<Rect>,
    /// Last known normal (non-maximized/minimized/fullscreen) outer desktop rect in points,
    /// used as a fallback reference when cascading a further detached window.
    pub(crate) rect: Option<Rect>,
    /// OS viewport id reported while this window renders.
    pub(crate) viewport_id: Option<ViewportId>,
    /// Last pass's tab strip rect in local viewport coordinates.
    pub(crate) strip_rect: Option<Rect>,
    /// Last pass's page area rect in local viewport coordinates.
    pub(crate) page_rect: Option<Rect>,
    /// One-shot flag asking `DocumentWindow` to raise and focus this window on its next pass.
    pub(crate) raise: bool,
}

impl PeerWindow {
    fn new(id: TabWindowId, rail_side: craft::behavior::DockSide, active_key: Option<u64>, rect: Option<Rect>, title: String) -> Self {
        Self {
            id,
            active_key,
            split: None,
            focus: Place::Main,
            dock: Arc::new(side_panels::default_workspace(rail_side)),
            dock_specs: Tracked::default(),
            dock_shown: Tracked::default(),
            screen_mode: ScreenMode::Standard,
            screen_mode_before_full_screen: ScreenMode::Standard,
            title,
            initial_rect: rect,
            rect,
            viewport_id: None,
            strip_rect: None,
            page_rect: None,
            raise: true,
        }
    }
}

/// Coordinates the root window and all detached peer windows on [`PdfCraftApp`].
pub(crate) struct TabWindows {
    /// Detached peer windows in creation order.
    pub(crate) peers: Vec<PeerWindow>,
    next_id: u64,
    /// The window currently focused by the user (commands, shortcuts and new files target it).
    pub(crate) focused: TabWindowId,
    /// The window currently being rendered (equals `focused` outside UI passes).
    pub(crate) drawing: TabWindowId,
    /// Saved active view key of [`TabWindowId::MAIN`] while another window is focused or drawn.
    pub(crate) main_active_key: Option<u64>,
    /// Last pass's tab strip rect of `MAIN` in local viewport coordinates.
    pub(crate) main_strip_rect: Option<Rect>,
    /// Last pass's page area rect of `MAIN` in local viewport coordinates.
    pub(crate) main_page_rect: Option<Rect>,
    /// Whether `ViewportId::ROOT` (`MAIN`) was closed while peer windows remain open.
    pub(crate) main_hidden: bool,
    /// One-shot flag to focus `ViewportId::ROOT`.
    pub(crate) raise_main: bool,
    /// Explicit target window for the next newly opened document (`+ Open`, file drop, etc.).
    pub(crate) open_target: Option<TabWindowId>,
    /// Window currently being closed by an active [`CloseGuard`](craft::quit::CloseGuard).
    pub(crate) closing_window: Option<TabWindowId>,
    /// Deferred operations collected during window UI passes.
    pub(crate) pending_ops: Vec<PendingWindowOp>,
    /// Whether `ViewportId::ROOT` (`MAIN`) reported OS focus on the previous pass, mirroring
    /// `DocumentWindow`'s focus-gain detection.
    main_had_os_focus: bool,
}

impl Default for TabWindows {
    fn default() -> Self {
        Self {
            peers: Vec::new(),
            next_id: 1,
            focused: TabWindowId::MAIN,
            drawing: TabWindowId::MAIN,
            main_active_key: None,
            main_strip_rect: None,
            main_page_rect: None,
            main_hidden: false,
            raise_main: false,
            open_target: None,
            closing_window: None,
            pending_ops: Vec::new(),
            main_had_os_focus: true,
        }
    }
}

impl TabWindows {
    fn alloc_id(&mut self) -> TabWindowId {
        let id = TabWindowId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    pub(crate) fn peer(&self, id: TabWindowId) -> Option<&PeerWindow> {
        self.peers.iter().find(|p| p.id == id)
    }

    pub(crate) fn peer_mut(&mut self, id: TabWindowId) -> Option<&mut PeerWindow> {
        self.peers.iter_mut().find(|p| p.id == id)
    }

    pub(crate) fn is_open(&self, id: TabWindowId) -> bool {
        if id.is_main() { !self.main_hidden } else { self.peer(id).is_some() }
    }

    pub(crate) fn viewport_of(&self, id: TabWindowId) -> Option<ViewportId> {
        if id.is_main() { (!self.main_hidden).then_some(ViewportId::ROOT) } else { self.peer(id).and_then(|p| p.viewport_id) }
    }

    pub(crate) fn strip_rect_of(&self, id: TabWindowId) -> Option<Rect> {
        if id.is_main() { self.main_strip_rect } else { self.peer(id).and_then(|p| p.strip_rect) }
    }

    pub(crate) fn page_rect_of(&self, id: TabWindowId) -> Option<Rect> {
        if id.is_main() { self.main_page_rect } else { self.peer(id).and_then(|p| p.page_rect) }
    }

    pub(crate) fn record_strip_rect(&mut self, id: TabWindowId, rect: Rect) {
        if id.is_main() {
            self.main_strip_rect = Some(rect);
        } else if let Some(peer) = self.peer_mut(id) {
            peer.strip_rect = Some(rect);
        }
    }

    pub(crate) fn record_page_rect(&mut self, id: TabWindowId, rect: Rect) {
        if id.is_main() {
            self.main_page_rect = Some(rect);
        } else if let Some(peer) = self.peer_mut(id) {
            peer.page_rect = Some(rect);
        }
    }

    pub(crate) fn active_key_of(&self, id: TabWindowId) -> Option<u64> {
        if id.is_main() { self.main_active_key } else { self.peer(id).and_then(|p| p.active_key) }
    }

    pub(crate) fn set_active_key(&mut self, id: TabWindowId, key: Option<u64>) {
        if id.is_main() {
            self.main_active_key = key;
        } else if let Some(peer) = self.peer_mut(id) {
            peer.active_key = key;
        }
    }
}

/// Snapshot of `PdfCraftApp`'s main-window UI fields saved while rendering a [`PeerWindow`].
struct SavedMainUi {
    active: Option<usize>,
    split: Option<Split>,
    focus: Place,
    dock: Arc<Workspace<PanelId>>,
    dock_specs: Tracked<DockSpecs>,
    dock_shown: Tracked<BTreeSet<PanelKey>>,
    screen_mode: ScreenMode,
    screen_mode_before_full_screen: ScreenMode,
    window_title: String,
    drawing: TabWindowId,
}

impl PdfCraftApp {
    /// The window that owns tab `index`.
    pub fn window_of(&self, index: usize) -> Option<TabWindowId> {
        self.views.get(index).map(|v| v.pane.window)
    }

    /// The window currently focused by the user.
    pub fn focused_window(&self) -> TabWindowId {
        self.tab_windows.focused
    }

    /// The window currently being rendered (or focused outside UI passes).
    pub(crate) fn current_window(&self) -> TabWindowId {
        self.tab_windows.drawing
    }

    /// All currently open application windows (`MAIN` first when visible, then peers in creation order).
    pub fn open_window_ids(&self) -> Vec<TabWindowId> {
        let mut ids = Vec::with_capacity(self.tab_windows.peers.len() + usize::from(!self.tab_windows.main_hidden));
        if !self.tab_windows.main_hidden {
            ids.push(TabWindowId::MAIN);
        }
        ids.extend(self.tab_windows.peers.iter().map(|p| p.id));
        ids
    }

    /// Number of open application windows.
    pub fn window_count(&self) -> usize {
        self.tab_windows.peers.len() + usize::from(!self.tab_windows.main_hidden)
    }

    /// Whether any secondary peer windows are currently open.
    pub fn has_peer_windows(&self) -> bool {
        !self.tab_windows.peers.is_empty()
    }

    /// All tab indices (in `self.views`) belonging to `window`.
    pub fn tabs_in_window(&self, window: TabWindowId) -> Vec<usize> {
        self.views.iter().enumerate().filter(|(_, v)| v.pane.window == window).map(|(i, _)| i).collect()
    }

    /// All tab indices belonging to `window` and `place`, in strip order.
    pub fn tabs_in_window_place(&self, window: TabWindowId, place: Place) -> Vec<usize> {
        self.views.iter().enumerate().filter(|(_, v)| v.pane.window == window && v.pane.place == place).map(|(i, _)| i).collect()
    }

    /// Whether a tab from `window` may be torn off into a brand-new window.
    ///
    /// A window with only a single tab cannot be stripped into another new window (it already
    /// holds just that one document), though its tab may still be dragged into another open
    /// window to merge them.
    pub fn can_detach_from(&self, window: TabWindowId) -> bool {
        !cfg!(target_arch = "wasm32") && self.tabs_in_window(window).len() > 1 && self.tab_windows.peers.len() < MAX_PEER_WINDOWS
    }

    /// Human-readable label for `window` in tab context menus ("Move tab to window ▸ …").
    pub fn window_label(&self, window: TabWindowId) -> String {
        let front = self
            .tab_windows
            .active_key_of(window)
            .and_then(|k| self.tab_with_key(k))
            .filter(|&i| self.window_of(i) == Some(window))
            .or_else(|| self.tabs_in_window(window).first().copied());
        let name = front
            .and_then(|i| crate::canvas::tab_label(self, i))
            .or_else(|| (window.is_main() && self.combine_showing()).then(|| tl!("Combine files").to_owned()));
        let count = self.tabs_in_window(window).len();
        match name {
            Some(title) if count > 1 => format!("{title} ({count})"),
            Some(title) => title,
            None => tl!("PdfCraft").to_owned(),
        }
    }

    /// Target window for newly opened documents: explicit pending target if still open, else
    /// the focused window if open, else any open window, else `MAIN`.
    pub(crate) fn effective_open_window(&self) -> TabWindowId {
        if let Some(target) = self.tab_windows.open_target
            && self.tab_windows.is_open(target)
        {
            return target;
        }
        if self.tab_windows.is_open(self.tab_windows.focused) {
            return self.tab_windows.focused;
        }
        self.open_window_ids().first().copied().unwrap_or(TabWindowId::MAIN)
    }

    /// Records that the next newly opened file should open in `window`.
    pub(crate) fn set_open_target_window(&mut self, window: TabWindowId) {
        self.tab_windows.open_target = Some(window);
    }

    /// Whether any detached peer window currently has OS focus, preferring this pass's live
    /// `ViewportInfo::focused` over the previous pass's cached `WindowHost::facts`.
    fn peer_has_os_focus(&self, ctx: &egui::Context) -> bool {
        let host = WindowHost::of(ctx);
        ctx.input(|i| {
            self.tab_windows.peers.iter().any(|peer| {
                let Some(vp) = peer.viewport_id else {
                    return false;
                };
                i.raw.viewports.get(&vp).and_then(|info| info.focused).or_else(|| host.facts(vp).map(|facts| facts.focused)).unwrap_or(false)
            })
        })
    }

    /// Whether any open application window currently has OS focus.
    pub(crate) fn any_window_focused(&self, ctx: &egui::Context) -> bool {
        if !self.tab_windows.main_hidden && ctx.input(|i| i.focused) {
            return true;
        }
        self.peer_has_os_focus(ctx)
    }

    /// Returns whether the active cross-window pointer during a tab drag is currently hovering
    /// over another open PdfCraft window's tab strip or page drop area.
    ///
    /// While true, the source strip disables `tear_off` so its window-level `TearOff` target
    /// never steals the mouse release from the destination window's `TabStrip` or `SplitViews`.
    pub(crate) fn other_window_wants_tab_drop(&self, ctx: &egui::Context, source_window: TabWindowId) -> bool {
        if self.window_count() <= 1 {
            return false;
        }
        let host = WindowHost::of(ctx);
        let Some(desktop) = host.desktop_pointer() else {
            return false;
        };
        let top_viewport = host.viewport_at(desktop);
        for other in self.open_window_ids() {
            if other == source_window {
                continue;
            }
            let Some(vp) = self.tab_windows.viewport_of(other) else {
                continue;
            };
            // Respect window z-order when the host knows which window is topmost at `desktop`.
            if let Some(top) = top_viewport
                && top != vp
            {
                continue;
            }
            let Some(local) = host.pointer_in(vp) else {
                continue;
            };
            if let Some(strip) = self.tab_windows.strip_rect_of(other)
                && strip.expand2(Vec2::new(4.0, CROSS_WINDOW_STRIP_PAD)).contains(local)
            {
                return true;
            }
            if let Some(page) = self.tab_windows.page_rect_of(other)
                && page.contains(local)
            {
                return true;
            }
        }
        false
    }

    /// Resolves a local `pointer` from `source_window` to desktop coordinates, preferring the
    /// live desktop pointer reported by [`WindowHost`].
    pub(crate) fn pointer_to_desktop(&self, ctx: &egui::Context, source_window: TabWindowId, local_pointer: Pos2) -> Option<Pos2> {
        let host = WindowHost::of(ctx);
        if let Some(desktop) = host.desktop_pointer() {
            return Some(desktop);
        }
        let vp = self.tab_windows.viewport_of(source_window)?;
        let facts = host.facts(vp)?;
        Some(facts.inner.min + local_pointer.to_vec2())
    }

    /// Computes an initial outer desktop rect for a newly detached window, either positioned
    /// around `desktop_pointer` (for drag tear-off) or cascaded from `source_window`.
    fn detached_window_rect(&self, ctx: &egui::Context, source_window: TabWindowId, desktop_pointer: Option<Pos2>) -> Option<Rect> {
        let host = WindowHost::of(ctx);
        let source_facts = self.tab_windows.viewport_of(source_window).and_then(|vp| host.facts(vp));
        let scale = source_facts.and_then(|f| f.scale).unwrap_or(1.0);
        let monitors = host.monitors();
        let probe = desktop_pointer.map(|ptr| Rect::from_min_size(ptr * scale, Vec2::splat(1.0))).or_else(|| {
            source_facts.map(|f| {
                let r = f.outer.unwrap_or(f.inner);
                Rect::from_min_max(r.min * scale, r.max * scale)
            })
        });
        let work_area = probe.and_then(|p| craft::behavior::placement::monitor_of(&monitors, p)).map(|m| m.points_at(scale));
        let source_size = source_facts.map(|f| f.outer.unwrap_or(f.inner).size());
        let source_normal = source_facts.is_some_and(|f| f.state == WindowState::Normal);
        let min_size = Vec2::from(crate::MIN_WINDOW_SIZE);
        let size = detached_window_size(source_size, source_normal, work_area.map(|a| a.size()), min_size);

        if let Some(ptr) = desktop_pointer {
            let mut min = ptr - DETACH_POINTER_OFFSET;
            if let Some(area) = work_area {
                let max_x = (area.right() - size.x).max(area.left());
                let max_y = (area.bottom() - size.y).max(area.top());
                min.x = min.x.clamp(area.left(), max_x);
                min.y = min.y.clamp(area.top(), max_y);
            }
            return Some(Rect::from_min_size(min, size));
        }

        let previous = source_facts
            .filter(|f| f.state == WindowState::Normal)
            .map(|f| f.outer.unwrap_or(f.inner))
            .or_else(|| self.tab_windows.peer(source_window).and_then(|p| p.rect))
            .or_else(|| source_facts.map(|f| f.outer.unwrap_or(f.inner)))?;
        Some(DocumentWindow::cascade_in(previous, size, &monitors, scale, 32.0))
    }

    /// Queues a tab tear-off to run once the current window pass finishes.
    pub(crate) fn queue_detach_tab(&mut self, view_key: u64, desktop_pointer: Option<Pos2>, source_window: TabWindowId) {
        self.tab_windows.pending_ops.push(PendingWindowOp::Detach { view_key, desktop_pointer, source_window });
    }

    /// Queues moving `view_key` into `target_window`'s `place` strip at strip index `to`.
    pub(crate) fn queue_move_tab_to_window(&mut self, view_key: u64, target_window: TabWindowId, place: Place, to: usize) {
        self.tab_windows.pending_ops.push(PendingWindowOp::MoveToWindow { view_key, target_window, place, to });
    }

    /// Queues closing `window` once the current window pass finishes.
    pub(crate) fn queue_close_window(&mut self, window: TabWindowId) {
        if !self.tab_windows.pending_ops.iter().any(|op| matches!(op, PendingWindowOp::CloseWindow(w) if *w == window)) {
            self.tab_windows.pending_ops.push(PendingWindowOp::CloseWindow(window));
        }
    }

    /// Queues merging all open windows into `into`.
    pub(crate) fn queue_merge_all_windows(&mut self, into: TabWindowId) {
        self.tab_windows.pending_ops.push(PendingWindowOp::MergeAll { into });
    }

    /// Focuses the window owning tab `index`, makes `index` active in it, and requests OS raise.
    pub fn focus_tab(&mut self, ctx: &egui::Context, index: usize) {
        let Some((window, key)) = self.views.get(index).map(|v| (v.pane.window, v.pane.key)) else {
            return;
        };
        if window.is_main() && self.tab_windows.main_hidden {
            self.tab_windows.main_hidden = false;
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        }
        self.tab_windows.set_active_key(window, Some(key));
        self.tab_windows.focused = window;
        self.tab_windows.drawing = window;
        self.active = Some(index);
        self.combine_tab.focused = false;
        self.raise_window(ctx, window);
    }

    /// Requests OS focus / raise for `window`.
    pub(crate) fn raise_window(&mut self, ctx: &egui::Context, window: TabWindowId) {
        if window.is_main() {
            self.tab_windows.raise_main = true;
            let _ = WindowHost::of(ctx).act(ViewportId::ROOT, WindowAction::Focus);
        } else if let Some(peer) = self.tab_windows.peer_mut(window) {
            peer.raise = true;
            if let Some(vp) = peer.viewport_id {
                let _ = WindowHost::of(ctx).act(vp, WindowAction::Focus);
            }
        }
        ctx.request_repaint();
    }

    /// Moves tab `index` out of its current window into a brand-new peer window, preserving
    /// its live document, unsaved edits, undo history, scroll and zoom.
    ///
    /// Returns the new window's [`TabWindowId`], or `None` if detaching was refused (e.g.
    /// the source window has only one tab, the window cap is reached, or the document has an
    /// active OCR review).
    pub fn detach_tab_to_new_window(&mut self, ctx: &egui::Context, index: usize, desktop_pointer: Option<Pos2>) -> Option<TabWindowId> {
        let (source_window, view_key, doc_id, old_place, old_group) =
            self.views.get(index).map(|v| (v.pane.window, v.pane.key, v.id, v.pane.place, v.group))?;

        if !self.can_detach_from(source_window) {
            return None;
        }
        if self.ocr_verify.holds_reading_of(doc_id) {
            self.focus_tab(ctx, index);
            self.ocr_verify.open = true;
            self.notify_tr("Accept or reject the OCR review before moving this document to a new window");
            return None;
        }

        let new_id = self.tab_windows.alloc_id();
        let rect = self.detached_window_rect(ctx, source_window, desktop_pointer);
        let title = crate::canvas::tab_label(self, index)
            .map(|name| {
                let mark = if self.has_unsaved_work(index) { " •" } else { "" };
                format!("{name}{mark} — PdfCraft")
            })
            .unwrap_or_else(|| "PdfCraft".to_owned());

        if let Some(view) = self.views.get_mut(index) {
            view.pane.window = new_id;
            view.pane.place = Place::Main;
            view.pane.placed = true;
            view.group = None;
        }
        if let Some(gid) = old_group {
            self.cleanup_empty_group(gid);
        }

        // Update the source window's active tab if the detached tab was shown there.
        if self.tab_windows.active_key_of(source_window) == Some(view_key) {
            let next = self.pick_replacement_tab(source_window, old_place, index);
            let next_key = next.and_then(|i| self.views.get(i)).map(|v| v.pane.key);
            self.tab_windows.set_active_key(source_window, next_key);
        }
        self.settle_window_split(source_window);

        let peer = PeerWindow::new(new_id, self.rail_side, Some(view_key), rect, title);
        self.tab_windows.peers.push(peer);
        self.tab_windows.focused = new_id;
        self.tab_windows.drawing = new_id;
        self.active = Some(index);
        self.combine_tab.focused = false;
        ctx.request_repaint();
        Some(new_id)
    }

    /// Moves tab `index` into `target_window`'s `place` strip at insertion index `to` (in
    /// strip order among `target_window`'s other tabs in `place`).
    ///
    /// If `index` came from another window and was that window's last remaining tab, the now-
    /// empty source window closes automatically.
    pub fn move_tab_to_window_at(&mut self, ctx: &egui::Context, index: usize, target_window: TabWindowId, place: Place, to: usize) -> Option<usize> {
        let (doc_id, key, source_window, old_place, old_group) =
            self.views.get(index).map(|v| (v.id, v.pane.key, v.pane.window, v.pane.place, v.group))?;

        if !self.tab_windows.is_open(target_window) {
            return None;
        }

        // Reordering within the same window and pane uses the existing strip reorder logic.
        if source_window == target_window && old_place == place {
            let tabs = self.tabs_in_window_place(target_window, place);
            self.move_tab_in_strip(index, &tabs, to);
            let landed = self.tab_with_key(key)?;
            self.tab_windows.set_active_key(target_window, Some(key));
            self.active = Some(landed);
            return Some(landed);
        }

        // Moving into Place::Second opens split view in that window if needed.
        if place == Place::Second {
            self.ensure_window_split(target_window);
        }

        // If target (window, place) already shows the same document, keep its view and drop the moving duplicate.
        if let Some(there) =
            self.views.iter().position(|v| v.id == doc_id && v.pane.window == target_window && v.pane.place == place && v.pane.key != key)
        {
            let keep_key = self.views.get(there).map(|v| v.pane.key);
            self.drop_view_preserving_windows(index);
            if let Some(gid) = old_group {
                self.cleanup_empty_group(gid);
            }
            if source_window != target_window {
                self.finish_source_window_after_removal(ctx, source_window, old_place, key, index);
            } else {
                self.settle_window_split(source_window);
            }
            let kept = keep_key.and_then(|k| self.tab_with_key(k));
            self.tab_windows.set_active_key(target_window, keep_key);
            self.tab_windows.focused = target_window;
            self.tab_windows.drawing = target_window;
            self.active = kept;
            self.combine_tab.focused = false;
            self.raise_window(ctx, target_window);
            return kept;
        }

        // Assign the tab to its new window and pane first.
        if let Some(view) = self.views.get_mut(index) {
            view.pane.window = target_window;
            view.pane.place = place;
            view.pane.placed = true;
            if source_window != target_window {
                view.group = None;
            }
        }

        // Place it at the requested index `to` among the target strip's tabs.
        let target_tabs = self.tabs_in_window_place(target_window, place);
        self.move_tab_in_strip(index, &target_tabs, to);

        if let Some(gid) = old_group {
            self.cleanup_empty_group(gid);
        }

        let landed = self.tab_with_key(key)?;
        self.tab_windows.set_active_key(target_window, Some(key));
        self.tab_windows.focused = target_window;
        self.tab_windows.drawing = target_window;
        self.active = Some(landed);
        self.combine_tab.focused = false;

        if source_window != target_window {
            self.finish_source_window_after_removal(ctx, source_window, old_place, key, index);
        } else {
            self.settle_window_split(source_window);
        }

        self.raise_window(ctx, target_window);
        ctx.request_repaint();
        Some(landed)
    }

    /// Merges every open window's tabs into `into`, preserving tab order, and closes all other
    /// windows.
    pub fn merge_all_windows(&mut self, ctx: &egui::Context, into: TabWindowId) {
        if self.window_count() <= 1 || !self.tab_windows.is_open(into) {
            return;
        }
        let active_key = self.tab_windows.active_key_of(into).or_else(|| self.active_key());
        for view in &mut self.views {
            if view.pane.window != into {
                view.pane.window = into;
                view.pane.place = Place::Main;
                view.pane.placed = true;
            }
        }
        // Remove duplicate twin views of the same document in `into` / `Place::Main`.
        let mut seen = std::collections::HashSet::new();
        for i in (0..self.views.len()).rev() {
            let Some((id, win, place)) = self.views.get(i).map(|v| (v.id, v.pane.window, v.pane.place)) else {
                continue;
            };
            if win == into && place == Place::Main && !seen.insert(id) {
                self.drop_view_preserving_windows(i);
            }
        }
        if into.is_main() {
            self.tab_windows.peers.clear();
            self.tab_windows.main_hidden = false;
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        } else {
            self.tab_windows.peers.retain(|p| p.id == into);
            if !self.tab_windows.main_hidden {
                self.tab_windows.main_hidden = true;
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        let chosen = active_key.and_then(|k| self.tab_with_key(k)).or_else(|| self.tabs_in_window(into).first().copied());
        let chosen_key = chosen.and_then(|i| self.views.get(i)).map(|v| v.pane.key);
        self.tab_windows.set_active_key(into, chosen_key);
        self.tab_windows.focused = into;
        self.tab_windows.drawing = into;
        self.active = chosen;
        self.raise_window(ctx, into);
        ctx.request_repaint();
    }

    /// After a tab leaves `source_window` (moved to another window or closed), either picks a
    /// replacement active tab for `source_window` or auto-closes `source_window` when it has
    /// no tabs left and another window is open.
    pub(crate) fn finish_source_window_after_removal(
        &mut self,
        ctx: &egui::Context,
        source_window: TabWindowId,
        old_place: Place,
        removed_key: u64,
        removed_index: usize,
    ) {
        let remaining = self.tabs_in_window(source_window);
        if remaining.is_empty() {
            let combine_keeps_main = source_window.is_main() && self.combine_tab.open;
            if !combine_keeps_main && self.window_count() > 1 {
                self.close_window_immediately(ctx, source_window);
                return;
            }
            self.tab_windows.set_active_key(source_window, None);
            self.settle_window_split(source_window);
            return;
        }
        if self.tab_windows.active_key_of(source_window) == Some(removed_key) {
            let next = self.pick_replacement_tab(source_window, old_place, removed_index);
            let next_key = next.and_then(|i| self.views.get(i)).map(|v| v.pane.key);
            self.tab_windows.set_active_key(source_window, next_key);
        }
        self.settle_window_split(source_window);
    }

    /// Picks the tab that should come forward in `window` after a tab at `old_place` / `old_index`
    /// left it.
    pub(crate) fn pick_replacement_tab(&self, window: TabWindowId, old_place: Place, old_index: usize) -> Option<usize> {
        let same_place = self.tabs_in_window_place(window, old_place);
        same_place
            .iter()
            .copied()
            .find(|&i| i >= old_index)
            .or_else(|| same_place.last().copied())
            .or_else(|| self.tabs_in_window(window).first().copied())
    }

    /// Removes a window immediately (no unsaved-changes prompt; caller already closed or moved
    /// its tabs). Hides `MAIN` when peer windows remain open; closes `ViewportId::ROOT` when
    /// the last open window closes.
    pub(crate) fn close_window_immediately(&mut self, ctx: &egui::Context, window: TabWindowId) {
        if window.is_main() {
            if self.tab_windows.peers.is_empty() {
                let _ = WindowHost::of(ctx).act(ViewportId::ROOT, WindowAction::Close);
                ctx.request_repaint();
                return;
            }
            self.tab_windows.main_hidden = true;
            self.tab_windows.main_active_key = None;
            self.tab_windows.main_strip_rect = None;
            self.tab_windows.main_page_rect = None;
            self.panes.split = None;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        } else {
            self.tab_windows.peers.retain(|p| p.id != window);
        }

        if self.tab_windows.main_hidden && self.tab_windows.peers.is_empty() {
            let _ = WindowHost::of(ctx).act(ViewportId::ROOT, WindowAction::Close);
            ctx.request_repaint();
            return;
        }

        if self.tab_windows.focused == window || !self.tab_windows.is_open(self.tab_windows.focused) {
            let fallback = self.open_window_ids().last().copied().unwrap_or(TabWindowId::MAIN);
            self.tab_windows.focused = fallback;
            self.tab_windows.drawing = fallback;
            self.active = self
                .tab_windows
                .active_key_of(fallback)
                .and_then(|k| self.tab_with_key(k))
                .or_else(|| self.tabs_in_window(fallback).first().copied());
            self.raise_window(ctx, fallback);
        }
        ctx.request_repaint();
    }

    /// Ensures split view in `window` is torn down if either pane in `window` is empty.
    fn settle_window_split(&mut self, window: TabWindowId) {
        let split_on = if window.is_main() { self.panes.split.is_some() } else { self.tab_windows.peer(window).is_some_and(|p| p.split.is_some()) };
        if !split_on {
            return;
        }
        let has_main = self.views.iter().any(|v| v.pane.window == window && v.pane.place == Place::Main);
        let has_second = self.views.iter().any(|v| v.pane.window == window && v.pane.place == Place::Second);
        if has_main && has_second {
            return;
        }
        if window.is_main() {
            self.panes.split = None;
        } else if let Some(peer) = self.tab_windows.peer_mut(window) {
            peer.split = None;
            peer.focus = Place::Main;
        }
        for v in &mut self.views {
            if v.pane.window == window && v.pane.place == Place::Second {
                v.pane.place = Place::Main;
            }
        }
    }

    fn ensure_window_split(&mut self, window: TabWindowId) {
        if window.is_main() {
            if self.panes.split.is_none() {
                self.panes.split = Some(Split { down: false, fraction: 0.5 });
            }
        } else if let Some(peer) = self.tab_windows.peer_mut(window)
            && peer.split.is_none()
        {
            peer.split = Some(Split { down: false, fraction: 0.5 });
        }
    }

    /// Removes a duplicate view without closing its underlying document.
    fn drop_view_preserving_windows(&mut self, index: usize) {
        let Some((key, id)) = self.views.get(index).map(|v| (v.pane.key, v.id)) else {
            return;
        };
        let active = self.active_key();
        self.views.remove(index);
        self.active = if active == Some(key) { self.views.iter().position(|v| v.id == id) } else { active.and_then(|k| self.tab_with_key(k)) };
    }

    /// Persists the focused window's current `self.active` (including `None`, e.g. Home or the
    /// Combine files tab) into `tab_windows`, and ensures `drawing == focused`.
    pub(crate) fn record_focused_window_state(&mut self) {
        if !self.tab_windows.is_open(self.tab_windows.focused) {
            let fallback = self.open_window_ids().first().copied().unwrap_or(TabWindowId::MAIN);
            self.tab_windows.focused = fallback;
            self.tab_windows.drawing = fallback;
            self.active =
                self.tab_windows.active_key_of(fallback).and_then(|k| self.tab_with_key(k)).filter(|&i| self.window_of(i) == Some(fallback));
            return;
        }
        let focused = self.tab_windows.focused;
        if let Some(i) = self.active {
            if let Some(win) = self.window_of(i)
                && self.tab_windows.is_open(win)
            {
                let key = self.views.get(i).map(|v| v.pane.key);
                self.tab_windows.set_active_key(win, key);
                if win != focused {
                    self.tab_windows.focused = win;
                }
            } else {
                self.active = None;
                self.tab_windows.set_active_key(focused, None);
            }
        } else {
            self.tab_windows.set_active_key(focused, None);
        }
        self.tab_windows.drawing = self.tab_windows.focused;
    }

    /// Restores `self.active` and `self.tab_windows.drawing` to the focused window's recorded
    /// active tab after per-window UI passes finish swapping `self.active`.
    pub(crate) fn restore_focused_window_state(&mut self) {
        if !self.tab_windows.is_open(self.tab_windows.focused) {
            self.tab_windows.focused = self.open_window_ids().first().copied().unwrap_or(TabWindowId::MAIN);
        }
        let focused = self.tab_windows.focused;
        self.tab_windows.drawing = focused;
        self.active = self.tab_windows.active_key_of(focused).and_then(|k| self.tab_with_key(k)).filter(|&i| self.window_of(i) == Some(focused));
    }

    /// Saves the focused window's current `self.active` before rendering windows, then swaps
    /// `self.active` to `MAIN`'s active tab so `MAIN` renders its own document.
    pub(crate) fn begin_main_window_pass(&mut self) {
        self.record_focused_window_state();

        // Set up `MAIN` for rendering.
        self.tab_windows.drawing = TabWindowId::MAIN;
        self.active = self.tab_windows.main_active_key.and_then(|k| self.tab_with_key(k)).filter(|&i| self.window_of(i) == Some(TabWindowId::MAIN));
    }

    /// Records `MAIN`'s active tab and focus after its shell pass finishes.
    pub(crate) fn end_main_window_pass(&mut self, ctx: &egui::Context) {
        let active_key = self.active.filter(|&i| self.window_of(i) == Some(TabWindowId::MAIN)).and_then(|i| self.views.get(i)).map(|v| v.pane.key);
        self.tab_windows.main_active_key = active_key;
        if self.tab_windows.raise_main {
            self.tab_windows.raise_main = false;
            let _ = WindowHost::of(ctx).act(ViewportId::ROOT, WindowAction::Focus);
        }
        let (main_os_focused, main_activated) = ctx.input(|i| {
            let os_focused = i.focused && i.raw.viewports.get(&ViewportId::ROOT).and_then(|v| v.focused).unwrap_or(true);
            let activated = os_focused
                && (i.pointer.any_pressed()
                    || i.events.iter().any(|e| {
                        matches!(
                            e,
                            egui::Event::WindowFocused(true)
                                | egui::Event::Key { pressed: true, .. }
                                | egui::Event::Text(_)
                                | egui::Event::MouseWheel { .. }
                        )
                    }));
            (os_focused, activated)
        });
        let main_focus_gained = main_os_focused && !std::mem::replace(&mut self.tab_windows.main_had_os_focus, main_os_focused);
        if (main_activated || main_focus_gained) && !self.tab_windows.main_hidden && !self.peer_has_os_focus(ctx) {
            // Focus switches back to MAIN when the user focuses or actively interacts with it.
            self.tab_windows.focused = TabWindowId::MAIN;
        }
    }

    /// Renders every detached [`PeerWindow`] in its own native OS viewport via [`DocumentWindow`],
    /// then drains all queued cross-window operations (`pending_ops`).
    pub(crate) fn show_peer_windows(&mut self, ui: &mut egui::Ui) {
        let peer_ids: Vec<TabWindowId> = self.tab_windows.peers.iter().map(|p| p.id).collect();
        for win_id in peer_ids {
            self.show_one_peer_window(ui, win_id);
        }
        let ctx = ui.ctx().clone();
        self.apply_pending_window_ops(&ctx);
        self.restore_focused_window_state();
    }

    fn show_one_peer_window(&mut self, ui: &mut egui::Ui, win_id: TabWindowId) {
        let Some((saved, rect, raise)) = self.swap_in_peer_id(win_id) else {
            return;
        };
        let initial_title = self.compute_window_title(win_id);
        self.window_title.clone_from(&initial_title);
        if let Some(peer) = self.tab_windows.peer_mut(win_id) {
            peer.title.clone_from(&initial_title);
        }

        let mut window = DocumentWindow::new(initial_title)
            .id_salt(("pdfcraft_peer_window", win_id.0))
            .overlay(|overlay| overlay.size_limits(SizeLimits::at_least(Vec2::from(crate::MIN_WINDOW_SIZE))));
        if let Some(rect) = rect {
            window = window.first_placed(rect);
        }
        if raise {
            window = window.raise();
        }

        let mut viewport_seen: Option<ViewportId> = None;
        let mut interacted = false;

        let shown = window.show(ui, |ui, _| {
            let ctx = ui.ctx().clone();
            let host = WindowHost::of(&ctx);
            let vp = host.current();
            // `DocumentWindow` runs a measuring pass (`is_sizing_pass`) on `ROOT`'s `Ui` before
            // rendering the peer viewport. Never read `ROOT`'s input or trigger side effects there,
            // or clicking/focusing `MAIN` would mark the peer as interacted and steal focus back.
            let real_pass = !ui.is_sizing_pass();
            let in_own_viewport = vp != ViewportId::ROOT || !host.viewports_available();
            if real_pass && in_own_viewport {
                viewport_seen = Some(vp);
            }

            let title = self.compute_window_title(win_id);
            self.window_title.clone_from(&title);
            if real_pass && in_own_viewport {
                ctx.accesskit_node_builder(egui::accesskit_root_id(), |root| root.set_label(title.as_str()));
            }

            crate::chrome::shell(self, ui);

            if !real_pass || !in_own_viewport {
                return;
            }
            if vp != ViewportId::ROOT
                && ctx.input(|i| {
                    i.pointer.any_pressed()
                        || i.events.iter().any(|e| {
                            matches!(
                                e,
                                egui::Event::WindowFocused(true)
                                    | egui::Event::Key { pressed: true, .. }
                                    | egui::Event::Text(_)
                                    | egui::Event::MouseWheel { .. }
                            )
                        })
                })
            {
                interacted = true;
            }
            if self.tab_windows.focused == win_id {
                self.shortcuts(&ctx);
            }
            self.follow_screen_mode_in(win_id);
            if self.tab_windows.focused == win_id {
                crate::dialogs::show(self, ui);
                crate::notices::show(self, ui);
            }
        });

        let output = shown.output;
        self.swap_out_peer_id(win_id, saved, viewport_seen, ui.ctx());
        if let Some(vp) = viewport_seen
            && vp != ViewportId::ROOT
        {
            // `craft-ui`'s `frame::end_pass` prunes every `PerViewport` record absent from
            // `ROOT`'s `raw.viewports`. On Frame 1 of a newly opened immediate viewport, `eframe`
            // constructed `ROOT`'s `RawInput` before the peer window existed, so `vp` is not yet
            // listed there. Without registering `vp` before `ROOT`'s `end_pass`, `craft-ui` prunes
            // `Record[vp].sink`, permanently orphaning the Win32 `HitSink` subclassed on `hwnd`
            // (causing Enlarge clicks and title-bar double-clicks to be swallowed on Windows).
            let ctx = ui.ctx();
            let peer_info = ctx.input_for(vp, |i| i.raw.viewports.get(&vp).cloned()).unwrap_or_default();
            ctx.input_mut(|i| {
                i.raw.viewports.entry(vp).or_insert(peer_info);
            });
        }

        if output.focus_gained || interacted {
            self.tab_windows.focused = win_id;
        }
        if output.close_requested.is_some() {
            self.queue_close_window(win_id);
        }
    }

    /// Runs `f` with the currently focused window's per-window UI state (`split`, `focus`, `dock`,
    /// `screen_mode`, `window_title`, `active`, `drawing`) swapped into `self`, then writes any
    /// changes back to that window and restores `MAIN`'s fields.
    ///
    /// Used when dispatching commands and computing command states in `prepare_raw_input` so
    /// window-scoped commands (Full Screen, Split View, Side Panel, Tools Pane, `Ctrl+Tab`, etc.)
    /// act on the focused peer window instead of `MAIN`.
    pub(crate) fn with_focused_window_state<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let win_id = self.tab_windows.focused;
        if win_id.is_main() || !self.tab_windows.is_open(win_id) {
            return f(self);
        }
        let Some((saved, _, _)) = self.swap_in_peer_state(win_id, false) else {
            return f(self);
        };
        let result = f(self);
        let stayed_focused = self.tab_windows.focused == win_id;
        let updated_active = self.active.filter(|&i| self.window_of(i) == Some(win_id)).and_then(|i| self.views.get(i)).map(|v| v.pane.key);
        let split = std::mem::replace(&mut self.panes.split, saved.split);
        let focus = std::mem::replace(&mut self.panes.focus, saved.focus);
        let dock = std::mem::replace(&mut self.dock, saved.dock);
        let dock_specs = std::mem::replace(&mut self.dock_specs, saved.dock_specs);
        let dock_shown = std::mem::replace(&mut self.dock_shown, saved.dock_shown);
        let screen_mode = std::mem::replace(&mut self.screen_mode, saved.screen_mode);
        let screen_mode_before_full_screen = std::mem::replace(&mut self.screen_mode_before_full_screen, saved.screen_mode_before_full_screen);
        let title = std::mem::replace(&mut self.window_title, saved.window_title);

        if let Some(peer) = self.tab_windows.peer_mut(win_id) {
            if stayed_focused {
                peer.active_key = updated_active;
            }
            peer.split = split;
            peer.focus = focus;
            peer.dock = dock;
            peer.dock_specs = dock_specs;
            peer.dock_shown = dock_shown;
            peer.screen_mode = screen_mode;
            peer.screen_mode_before_full_screen = screen_mode_before_full_screen;
            peer.title = title;
        }
        self.restore_focused_window_state();
        result
    }

    fn swap_in_peer_id(&mut self, win_id: TabWindowId) -> Option<(SavedMainUi, Option<Rect>, bool)> {
        self.swap_in_peer_state(win_id, true)
    }

    fn swap_in_peer_state(&mut self, win_id: TabWindowId, take_raise: bool) -> Option<(SavedMainUi, Option<Rect>, bool)> {
        let peer = self.tab_windows.peer_mut(win_id)?;
        let active_key = peer.active_key;
        let initial_rect = peer.initial_rect;
        let raise = if take_raise { std::mem::take(&mut peer.raise) } else { false };
        let split = peer.split;
        let focus = peer.focus;
        let dock = Arc::clone(&peer.dock);
        let peer_specs = std::mem::take(&mut peer.dock_specs);
        let peer_shown = std::mem::take(&mut peer.dock_shown);
        let screen_mode = peer.screen_mode;
        let screen_mode_before_full_screen = peer.screen_mode_before_full_screen;

        let saved = SavedMainUi {
            active: self.active,
            split: std::mem::replace(&mut self.panes.split, split),
            focus: std::mem::replace(&mut self.panes.focus, focus),
            dock: std::mem::replace(&mut self.dock, dock),
            dock_specs: std::mem::replace(&mut self.dock_specs, peer_specs),
            dock_shown: std::mem::replace(&mut self.dock_shown, peer_shown),
            screen_mode: std::mem::replace(&mut self.screen_mode, screen_mode),
            screen_mode_before_full_screen: std::mem::replace(&mut self.screen_mode_before_full_screen, screen_mode_before_full_screen),
            window_title: std::mem::take(&mut self.window_title),
            drawing: self.tab_windows.drawing,
        };
        self.tab_windows.drawing = win_id;
        self.active = active_key.and_then(|k| self.tab_with_key(k)).filter(|&i| self.window_of(i) == Some(win_id));
        Some((saved, initial_rect, raise))
    }

    fn swap_out_peer_id(&mut self, win_id: TabWindowId, saved: SavedMainUi, viewport_seen: Option<ViewportId>, ctx: &egui::Context) {
        let active_key = self.active.filter(|&i| self.window_of(i) == Some(win_id)).and_then(|i| self.views.get(i)).map(|v| v.pane.key);
        let split = std::mem::replace(&mut self.panes.split, saved.split);
        let focus = std::mem::replace(&mut self.panes.focus, saved.focus);
        let dock = std::mem::replace(&mut self.dock, saved.dock);
        let dock_specs = std::mem::replace(&mut self.dock_specs, saved.dock_specs);
        let dock_shown = std::mem::replace(&mut self.dock_shown, saved.dock_shown);
        let screen_mode = std::mem::replace(&mut self.screen_mode, saved.screen_mode);
        let screen_mode_before_full_screen = std::mem::replace(&mut self.screen_mode_before_full_screen, saved.screen_mode_before_full_screen);
        let title = std::mem::replace(&mut self.window_title, saved.window_title);
        self.active = saved.active;
        self.tab_windows.drawing = saved.drawing;

        if let Some(peer) = self.tab_windows.peer_mut(win_id) {
            peer.active_key = active_key;
            peer.split = split;
            peer.focus = focus;
            peer.dock = dock;
            peer.dock_specs = dock_specs;
            peer.dock_shown = dock_shown;
            peer.screen_mode = screen_mode;
            peer.screen_mode_before_full_screen = screen_mode_before_full_screen;
            peer.title = title;
            if let Some(vp) = viewport_seen {
                peer.viewport_id = Some(vp);
                if let Some(facts) = WindowHost::of(ctx).facts(vp) {
                    // Once the OS viewport has opened and reported its geometry, stop passing
                    // `first_placed` so OS moves, resizes, maximizes and restores are never overridden.
                    peer.initial_rect = None;
                    if facts.state == WindowState::Normal {
                        peer.rect = Some(facts.outer.unwrap_or(facts.inner));
                    }
                }
            }
        }
    }

    /// Computes the title bar / OS title string for `window` from its front tab.
    pub(crate) fn compute_window_title(&self, window: TabWindowId) -> String {
        let front = self.pane_front(Place::Main).filter(|&i| self.window_of(i) == Some(window));
        let dirty = front.is_some_and(|i| self.has_unsaved_work(i));
        let mark = if dirty { " •" } else { "" };
        let name = front
            .and_then(|i| crate::canvas::tab_label(self, i))
            .or_else(|| (window.is_main() && self.combine_showing()).then(|| tl!("Combine files").to_owned()));
        name.map_or_else(|| "PdfCraft".to_owned(), |n| format!("{n}{mark} — PdfCraft"))
    }

    /// Applies `follow_screen_mode` only to views belonging to `window`.
    fn follow_screen_mode_in(&mut self, window: TabWindowId) {
        let on = self.full_screen();
        for view in &mut self.views {
            if view.pane.window != window {
                continue;
            }
            if on {
                view.enter_full_screen(self.full_screen_fill);
            } else {
                view.leave_presentation();
            }
        }
    }

    /// Executes queued cross-window operations safely outside any active peer-window swap.
    pub(crate) fn apply_pending_window_ops(&mut self, ctx: &egui::Context) {
        let ops = std::mem::take(&mut self.tab_windows.pending_ops);
        for op in ops {
            match op {
                PendingWindowOp::Detach { view_key, desktop_pointer, source_window } => {
                    if let Some(index) = self.tab_with_key(view_key)
                        && self.window_of(index) == Some(source_window)
                    {
                        self.detach_tab_to_new_window(ctx, index, desktop_pointer);
                    }
                }
                PendingWindowOp::MoveToWindow { view_key, target_window, place, to } => {
                    if let Some(index) = self.tab_with_key(view_key) {
                        self.move_tab_to_window_at(ctx, index, target_window, place, to);
                    }
                }
                PendingWindowOp::CloseWindow(window) => {
                    self.request_close_window(ctx, window);
                }
                PendingWindowOp::MergeAll { into } => {
                    self.merge_all_windows(ctx, into);
                }
            }
        }
    }

    /// Returns the front tabs currently visible across ALL open windows (main + peers + splits),
    /// so off-screen gesture cancellation never cancels gestures in visible peer windows.
    pub(crate) fn all_window_front_views(&self) -> Vec<usize> {
        let mut shown = Vec::new();
        for win in self.open_window_ids() {
            let main_front = self
                .tab_windows
                .active_key_of(win)
                .and_then(|k| self.tab_with_key(k))
                .filter(|&i| self.window_of(i) == Some(win) && self.place_of(i) == Some(Place::Main))
                .or_else(|| self.latest_in_window_place(win, Place::Main));
            if let Some(i) = main_front
                && !shown.contains(&i)
            {
                shown.push(i);
            }
            let has_split = if win.is_main() { self.panes.split.is_some() } else { self.tab_windows.peer(win).is_some_and(|p| p.split.is_some()) };
            if has_split
                && let Some(second) = self.latest_in_window_place(win, Place::Second)
                && !shown.contains(&second)
            {
                shown.push(second);
            }
        }
        shown
    }

    /// Latest-shown tab in `(window, place)`.
    pub(crate) fn latest_in_window_place(&self, window: TabWindowId, place: Place) -> Option<usize> {
        self.views
            .iter()
            .enumerate()
            .filter(|(_, v)| v.pane.window == window && v.pane.place == place)
            .max_by_key(|(i, v)| (v.pane.shown_seq, std::cmp::Reverse(*i)))
            .map(|(i, _)| i)
    }
}

/// Per-viewport `egui::Plugin` that defers a same-frame `PointerGone` accompanying a primary
/// button release by one pass on EVERY viewport (root and detached peer windows alike), so
/// `TabStrip::tear_off` always observes the release pointer position when tearing tabs out of
/// any window on Windows.
#[derive(Default)]
struct PointerReleasePreserver {
    deferred: std::collections::HashMap<ViewportId, bool>,
}

impl egui::Plugin for PointerReleasePreserver {
    fn debug_name(&self) -> &'static str {
        "pdfcraft_pointer_release_preserver"
    }

    fn input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        let deferred = self.deferred.entry(input.viewport_id).or_default();
        preserve_release_pointer_on_gone_in(input, deferred);
    }
}

/// Installs [`PointerReleasePreserver`] once per `egui::Context`.
pub(crate) fn ensure_pointer_release_plugin(ctx: &egui::Context) {
    if ctx.plugin_opt::<PointerReleasePreserver>().is_none() {
        ctx.add_plugin(PointerReleasePreserver::default());
    }
}

/// Defers a same-frame `PointerGone` accompanying a primary button release by one pass so
/// `latest_pos()` stays valid while `TabStrip::tear_off` reads the drop coordinates.
fn preserve_release_pointer_on_gone_in(raw: &mut egui::RawInput, deferred: &mut bool) {
    let has_pointer_move = raw.events.iter().any(|e| matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. }));
    if *deferred {
        *deferred = false;
        if !has_pointer_move && !raw.events.iter().any(|e| matches!(e, egui::Event::PointerGone)) {
            raw.events.push(egui::Event::PointerGone);
        }
    }
    let has_primary_release =
        raw.events.iter().any(|e| matches!(e, egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed: false, .. }));
    let has_gone = raw.events.iter().any(|e| matches!(e, egui::Event::PointerGone));
    if has_primary_release && has_gone {
        raw.events.retain(|e| !matches!(e, egui::Event::PointerGone));
        *deferred = true;
    }
}

/// Chooses the initial normal size for a newly detached window.
///
/// When the source window is maximized or full screen, avoids copying its full-screen dimensions
/// so the detached window opens visibly un-maximized and Maximize/Restore remain clearly distinct.
fn detached_window_size(source_size: Option<Vec2>, source_normal: bool, work_size: Option<Vec2>, min_size: Vec2) -> Vec2 {
    let mut size = if source_normal { source_size.unwrap_or(DEFAULT_DETACHED_SIZE) } else { DEFAULT_DETACHED_SIZE };
    if let Some(work) = work_size
        && work.x > 0.0
        && work.y > 0.0
    {
        if size.x >= work.x {
            size.x = (work.x * 0.9).floor();
        }
        if size.y >= work.y {
            size.y = (work.y * 0.9).floor();
        }
        let floor = min_size.min(work);
        size = size.clamp(floor, work);
    } else {
        size = size.max(min_size);
    }
    size
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    use super::*;
    use craft::ui::dialog::UnsavedChangesDialog;
    use egui::accesskit::Role;
    use egui_kittest::{Harness, kittest::Queryable};

    const FIXTURE: &[u8] = include_bytes!("../tests/data/form.pdf");

    fn tab_names(app: &PdfCraftApp, window: TabWindowId) -> Vec<String> {
        app.tabs_in_window(window)
            .into_iter()
            .filter_map(|i| app.views.get(i))
            .filter_map(|v| app.session.get(v.id))
            .map(|d| d.name.clone())
            .collect()
    }

    #[test]
    fn single_tab_window_cannot_be_torn_off() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "only.pdf", None, FIXTURE.to_vec()).unwrap();

        assert!(!app.can_detach_from(TabWindowId::MAIN));
        assert_eq!(app.detach_tab_to_new_window(&ctx, 0, None), None);
        assert_eq!(app.window_count(), 1);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["only.pdf"]);
    }

    #[test]
    fn detach_from_four_tabs_preserves_unsaved_edits_and_allows_opening_new_files_in_peer() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf", "d.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        // Make an unsaved edit to b.pdf (index 1) and change its zoom.
        app.active = Some(1);
        let b_id = app.views[1].id;
        app.views[1].view.zoom = 1.75;
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert!(app.session.get(b_id).unwrap().dirty);

        // Detach b.pdf into its own peer window.
        assert!(app.can_detach_from(TabWindowId::MAIN));
        let w2 = app.detach_tab_to_new_window(&ctx, 1, Some(Pos2::new(500.0, 200.0))).expect("detach should succeed");
        assert_ne!(w2, TabWindowId::MAIN);
        assert_eq!(app.window_count(), 2);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "c.pdf", "d.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf"]);
        assert_eq!(app.focused_window(), w2);

        // Live document edits, undo history and view zoom are preserved.
        let b_idx = app.tabs_in_window(w2)[0];
        let detached_doc = app.session.get(app.views[b_idx].id).unwrap();
        assert!(detached_doc.dirty);
        assert!(detached_doc.can_undo().is_some());
        assert!((app.views[b_idx].view.zoom - 1.75).abs() < 1e-6);

        // With only 1 tab in w2, w2 cannot tear its lone tab off into yet another window.
        assert!(!app.can_detach_from(w2));
        assert_eq!(app.detach_tab_to_new_window(&ctx, b_idx, None), None);

        // Opening a new file while w2 is focused places it inside w2.
        app.open_bytes(&ctx, "e.pdf", None, FIXTURE.to_vec()).unwrap();
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "c.pdf", "d.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf", "e.pdf"]);
        assert!(app.can_detach_from(w2));
    }

    #[test]
    fn move_tab_between_windows_at_exact_position_and_auto_close_empty_window() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf", "d.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        let w2 = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "c.pdf", "d.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf"]);

        // Move w2's lone tab (b.pdf) back into MAIN at index 1 (between a.pdf and c.pdf).
        let b_idx = app.tabs_in_window(w2)[0];
        app.move_tab_to_window_at(&ctx, b_idx, TabWindowId::MAIN, Place::Main, 1).unwrap();

        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "b.pdf", "c.pdf", "d.pdf"]);
        assert_eq!(app.window_count(), 1, "now-empty peer window should auto-close");
        assert!(!app.has_peer_windows());
        assert_eq!(app.focused_window(), TabWindowId::MAIN);
    }

    #[test]
    fn drag_tabs_between_any_windows_at_chosen_positions() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf", "d.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        let w2 = app.detach_tab_to_new_window(&ctx, 3, None).unwrap();
        app.open_bytes(&ctx, "e.pdf", None, FIXTURE.to_vec()).unwrap();
        // MAIN: [a, b, c], w2: [d, e]
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "b.pdf", "c.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["d.pdf", "e.pdf"]);

        // Move c.pdf from MAIN to w2 at position 0 (before d.pdf).
        let c_idx = app.tabs_in_window(TabWindowId::MAIN)[2];
        app.move_tab_to_window_at(&ctx, c_idx, w2, Place::Main, 0).unwrap();
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "b.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["c.pdf", "d.pdf", "e.pdf"]);

        // Move e.pdf from w2 to MAIN at position 1 (between a.pdf and b.pdf).
        let e_idx = app.tabs_in_window(w2)[2];
        app.move_tab_to_window_at(&ctx, e_idx, TabWindowId::MAIN, Place::Main, 1).unwrap();
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "e.pdf", "b.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["c.pdf", "d.pdf"]);
    }

    #[test]
    fn closing_main_window_hides_it_while_peer_remains_open() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "a.pdf", None, FIXTURE.to_vec()).unwrap();
        app.open_bytes(&ctx, "b.pdf", None, FIXTURE.to_vec()).unwrap();
        let w2 = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();

        app.request_close_window(&ctx, TabWindowId::MAIN);
        assert!(app.tab_windows.main_hidden);
        assert_eq!(app.window_count(), 1);
        assert_eq!(app.open_window_ids(), vec![w2]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf"]);
        assert_eq!(app.focused_window(), w2);
    }

    #[test]
    fn closing_peer_window_with_unsaved_edits_guards_only_that_window() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "a.pdf", None, FIXTURE.to_vec()).unwrap();
        app.open_bytes(&ctx, "b.pdf", None, FIXTURE.to_vec()).unwrap();
        let w2 = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        // Edit b.pdf in w2.
        assert!(app.apply_edit(&ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));

        app.request_close_window(&ctx, w2);
        assert!(app.dialogs.is_open::<UnsavedChangesDialog>());
        assert_eq!(app.window_count(), 2);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf"]);
    }

    #[test]
    fn merge_all_windows_combines_every_window() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        let _w2 = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        let c_idx = app.tabs_in_window(TabWindowId::MAIN)[1];
        let _w3 = app.detach_tab_to_new_window(&ctx, c_idx, None).unwrap();
        assert_eq!(app.window_count(), 3);

        app.merge_all_windows(&ctx, TabWindowId::MAIN);
        assert_eq!(app.window_count(), 1);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "b.pdf", "c.pdf"]);
    }

    #[test]
    fn pointer_gone_with_primary_release_is_deferred_one_pass_per_viewport() {
        use egui::Plugin as _;

        let ctx = egui::Context::default();
        let mut plugin = PointerReleasePreserver::default();
        let peer_vp = ViewportId::from_hash_of("peer-test-vp");

        for vp in [ViewportId::ROOT, peer_vp] {
            let mut release_frame = egui::RawInput {
                viewport_id: vp,
                events: vec![
                    egui::Event::PointerButton {
                        pos: Pos2::new(1500.0, 300.0),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerGone,
                ],
                ..Default::default()
            };
            plugin.input_hook(&ctx, &mut release_frame);
            assert!(!release_frame.events.iter().any(|e| matches!(e, egui::Event::PointerGone)));
            assert_eq!(plugin.deferred.get(&vp).copied(), Some(true));
        }

        // Next pass on peer viewport replays PointerGone without touching ROOT's deferred flag.
        let mut peer_next = egui::RawInput { viewport_id: peer_vp, ..Default::default() };
        plugin.input_hook(&ctx, &mut peer_next);
        assert!(peer_next.events.iter().any(|e| matches!(e, egui::Event::PointerGone)));
        assert_eq!(plugin.deferred.get(&peer_vp).copied(), Some(false));
        assert_eq!(plugin.deferred.get(&ViewportId::ROOT).copied(), Some(true));

        let mut root_next = egui::RawInput { viewport_id: ViewportId::ROOT, ..Default::default() };
        plugin.input_hook(&ctx, &mut root_next);
        assert!(root_next.events.iter().any(|e| matches!(e, egui::Event::PointerGone)));
        assert_eq!(plugin.deferred.get(&ViewportId::ROOT).copied(), Some(false));
    }

    #[test]
    fn dragging_a_tab_out_of_strip_in_harness_detaches_to_peer_window() {
        let mut h = Harness::builder().with_size(Vec2::new(1400.0, 900.0)).build_eframe(|cc| {
            PdfCraftApp::install_runtime(&cc.egui_ctx);
            let mut app = PdfCraftApp::for_unit_tests();
            app.open_bytes(&cc.egui_ctx, "first.pdf", None, FIXTURE.to_vec()).unwrap();
            app.open_bytes(&cc.egui_ctx, "second.pdf", None, FIXTURE.to_vec()).unwrap();
            app.open_bytes(&cc.egui_ctx, "third.pdf", None, FIXTURE.to_vec()).unwrap();
            app
        });
        h.run_steps(4);
        assert_eq!(h.state().window_count(), 1);

        let tab_rect = h.get_by_role_and_label(Role::Tab, "second.pdf").rect();
        let start = tab_rect.center();
        // Drop onto the mode bar below the tab strip (outside the strip and outside SplitViews).
        let outside = Pos2::new(start.x, tab_rect.bottom() + 26.0);

        h.event(egui::Event::PointerMoved(start));
        h.event(egui::Event::PointerButton { pos: start, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE });
        h.run_steps(1);
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            h.event(egui::Event::PointerMoved(start.lerp(outside, t)));
            h.run_steps(1);
        }
        // Simulate Windows releasing outside the strip with same-frame PointerGone.
        h.event(egui::Event::PointerButton { pos: outside, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::PointerGone);
        h.run_steps(4);

        assert_eq!(h.state().window_count(), 2, "releasing dragged tab outside strip should spawn a peer window");
        let peers: Vec<TabWindowId> = h.state().open_window_ids().into_iter().filter(|w| !w.is_main()).collect();
        assert_eq!(peers.len(), 1);
        let peer_id = peers[0];
        assert_eq!(tab_names(h.state(), TabWindowId::MAIN), vec!["first.pdf", "third.pdf"]);
        assert_eq!(tab_names(h.state(), peer_id), vec!["second.pdf"]);

        // Opening a new file while the detached peer window is focused adds it to that peer window and renders cleanly.
        let ctx = h.ctx.clone();
        h.state_mut().open_bytes(&ctx, "fourth.pdf", None, FIXTURE.to_vec()).unwrap();
        h.run_steps(4);
        assert_eq!(tab_names(h.state(), peer_id), vec!["second.pdf", "fourth.pdf"]);
        assert_eq!(tab_names(h.state(), TabWindowId::MAIN), vec!["first.pdf", "third.pdf"]);
    }

    #[test]
    fn dragging_a_lone_tab_out_of_strip_in_harness_does_not_detach() {
        let mut h = Harness::builder().with_size(Vec2::new(1400.0, 900.0)).build_eframe(|cc| {
            PdfCraftApp::install_runtime(&cc.egui_ctx);
            let mut app = PdfCraftApp::for_unit_tests();
            app.open_bytes(&cc.egui_ctx, "solo.pdf", None, FIXTURE.to_vec()).unwrap();
            app
        });
        h.run_steps(4);
        assert_eq!(h.state().window_count(), 1);

        let tab_rect = h.get_by_role_and_label(Role::Tab, "solo.pdf").rect();
        let start = tab_rect.center();
        let outside = Pos2::new(start.x, tab_rect.bottom() + 26.0);

        h.event(egui::Event::PointerMoved(start));
        h.event(egui::Event::PointerButton { pos: start, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE });
        h.run_steps(1);
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            h.event(egui::Event::PointerMoved(start.lerp(outside, t)));
            h.run_steps(1);
        }
        h.event(egui::Event::PointerButton { pos: outside, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE });
        h.run_steps(4);

        assert_eq!(h.state().window_count(), 1, "a single-tab window must not tear off into a new window");
        assert_eq!(tab_names(h.state(), TabWindowId::MAIN), vec!["solo.pdf"]);
    }

    #[test]
    fn closing_last_tab_in_peer_window_closes_peer_window() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "a.pdf", None, FIXTURE.to_vec()).unwrap();
        app.open_bytes(&ctx, "b.pdf", None, FIXTURE.to_vec()).unwrap();
        let w2 = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        assert_eq!(app.window_count(), 2);

        let b_idx = app.tabs_in_window(w2)[0];
        app.close_tab(b_idx);
        assert_eq!(app.window_count(), 1);
        assert!(!app.has_peer_windows());
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf"]);
        assert_eq!(app.focused_window(), TabWindowId::MAIN);
    }

    #[test]
    fn tab_context_menu_actions_detach_move_and_merge_windows() {
        use crate::menus::tab_context::Action;

        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        let b_key = app.views[1].pane.key;
        app.tab_action(&ctx, Action::MoveToNewWindow(b_key));
        app.apply_pending_window_ops(&ctx);
        assert_eq!(app.window_count(), 2);

        let w2 = app.open_window_ids().into_iter().find(|w| !w.is_main()).unwrap();
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "c.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf"]);

        let c_key = app.views[app.tabs_in_window(TabWindowId::MAIN)[1]].pane.key;
        app.tab_action(&ctx, Action::MoveToWindow { tab: c_key, window: w2 });
        app.apply_pending_window_ops(&ctx);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf"]);
        assert_eq!(tab_names(&app, w2), vec!["b.pdf", "c.pdf"]);

        app.tab_action(&ctx, Action::MergeAllWindows(TabWindowId::MAIN));
        app.apply_pending_window_ops(&ctx);
        assert_eq!(app.window_count(), 1);
        assert_eq!(tab_names(&app, TabWindowId::MAIN), vec!["a.pdf", "b.pdf", "c.pdf"]);
    }

    #[test]
    fn closing_last_window_preserves_open_session_for_reopen() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.reopen_last_session = true;
        app.open_bytes(&ctx, "a.pdf", Some("/tmp/a.pdf".into()), FIXTURE.to_vec()).unwrap();
        app.open_bytes(&ctx, "b.pdf", Some("/tmp/b.pdf".into()), FIXTURE.to_vec()).unwrap();
        assert_eq!(app.window_count(), 1);

        // Closing the sole MAIN window via the integrated title-bar close button must keep its
        // open tabs intact until save() snapshots `last_session`.
        app.request_close_window(&ctx, TabWindowId::MAIN);
        let saved = app.session_to_save();
        assert_eq!(saved.documents.len(), 2, "last window close must preserve open documents for session restore");
        assert!(saved.documents.iter().any(|d| d.path.ends_with("a.pdf")));
        assert!(saved.documents.iter().any(|d| d.path.ends_with("b.pdf")));

        // Same when MAIN was hidden and only a peer window remains open.
        let mut app2 = PdfCraftApp::for_unit_tests();
        app2.reopen_last_session = true;
        app2.open_bytes(&ctx, "a.pdf", Some("/tmp/a.pdf".into()), FIXTURE.to_vec()).unwrap();
        app2.open_bytes(&ctx, "b.pdf", Some("/tmp/b.pdf".into()), FIXTURE.to_vec()).unwrap();
        let w2 = app2.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        app2.open_bytes(&ctx, "c.pdf", Some("/tmp/c.pdf".into()), FIXTURE.to_vec()).unwrap();
        // Close MAIN first (hides MAIN, leaving w2 as the sole open window with b.pdf and c.pdf).
        app2.request_close_window(&ctx, TabWindowId::MAIN);
        assert_eq!(app2.window_count(), 1);
        assert_eq!(app2.open_window_ids(), vec![w2]);

        // Closing the sole remaining peer window preserves b.pdf and c.pdf for session restore.
        app2.request_close_window(&ctx, w2);
        let saved2 = app2.session_to_save();
        assert_eq!(saved2.documents.len(), 2);
        assert!(saved2.documents.iter().any(|d| d.path.ends_with("b.pdf")));
        assert!(saved2.documents.iter().any(|d| d.path.ends_with("c.pdf")));
    }

    #[test]
    fn detached_window_size_avoids_full_screen_dimensions_from_maximized_source() {
        let min = Vec2::from(crate::MIN_WINDOW_SIZE);
        let work = Vec2::new(1920.0, 1032.0);
        // Maximized source window must not spawn a full-screen "normal" detached window.
        let from_max = detached_window_size(Some(Vec2::new(1920.0, 1032.0)), false, Some(work), min);
        assert_eq!(from_max, DEFAULT_DETACHED_SIZE);
        assert!(from_max.x < work.x && from_max.y < work.y);

        // Normal source window smaller than the monitor work area keeps its size.
        let from_normal = detached_window_size(Some(Vec2::new(1300.0, 860.0)), true, Some(work), min);
        assert_eq!(from_normal, Vec2::new(1300.0, 860.0));

        // On a smaller laptop monitor where DEFAULT_DETACHED_SIZE exceeds work height, shrink
        // overflowing axes to 90% so Maximize and Restore stay visibly distinct.
        let laptop = Vec2::new(1366.0, 720.0);
        let on_laptop = detached_window_size(Some(laptop), false, Some(laptop), min);
        assert_eq!(on_laptop, Vec2::new(1100.0, 648.0));
        assert!(on_laptop.x < laptop.x && on_laptop.y < laptop.y);
    }

    #[test]
    fn peer_window_clears_initial_placement_once_opened() {
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|cc| {
            PdfCraftApp::install_runtime(&cc.egui_ctx);
            let mut app = PdfCraftApp::for_unit_tests();
            app.open_bytes(&cc.egui_ctx, "first.pdf", None, FIXTURE.to_vec()).unwrap();
            app.open_bytes(&cc.egui_ctx, "second.pdf", None, FIXTURE.to_vec()).unwrap();
            let _ = app.detach_tab_to_new_window(&cc.egui_ctx, 1, Some(Pos2::new(300.0, 120.0))).unwrap();
            app
        });
        assert!(h.state().tab_windows.peers[0].initial_rect.is_some(), "initial_rect seeds opening placement");
        let normal_outer = Rect::from_min_size(Pos2::new(160.0, 102.0), Vec2::new(1100.0, 800.0));
        {
            let vp = h.input_mut().viewports.entry(ViewportId::ROOT).or_default();
            vp.inner_rect = Some(normal_outer);
            vp.outer_rect = Some(normal_outer);
            vp.maximized = Some(false);
        }
        h.run_steps(2);
        let peer = &h.state().tab_windows.peers[0];
        assert!(
            peer.initial_rect.is_none(),
            "once the viewport reports its geometry, initial_rect must clear so first_placed never overrides Maximize/Restore/resize"
        );
        assert_eq!(peer.rect, Some(normal_outer));

        // Maximizing the window must not overwrite the cached normal rect or re-arm initial_rect.
        let max_outer = Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1032.0));
        {
            let vp = h.input_mut().viewports.entry(ViewportId::ROOT).or_default();
            vp.inner_rect = Some(max_outer);
            vp.outer_rect = Some(max_outer);
            vp.maximized = Some(true);
        }
        h.run_steps(2);
        let peer = &h.state().tab_windows.peers[0];
        assert!(peer.initial_rect.is_none());
        assert_eq!(peer.rect, Some(normal_outer), "maximized bounds must not overwrite cached normal rect");
    }

    struct MultiViewportRig {
        ctx: egui::Context,
        app: PdfCraftApp,
        frame: eframe::Frame,
    }

    mod multi_vp {
        use super::*;
        use std::cell::RefCell;
        use std::collections::HashMap;

        thread_local! {
            static CHILD_EVENTS: RefCell<HashMap<ViewportId, Vec<egui::Event>>> = RefCell::new(HashMap::new());
            static INFOS: RefCell<HashMap<ViewportId, egui::ViewportInfo>> = RefCell::new(HashMap::new());
            static BUILDERS: RefCell<HashMap<ViewportId, egui::ViewportBuilder>> = RefCell::new(HashMap::new());
            static CHILDREN: RefCell<Vec<ViewportId>> = const { RefCell::new(Vec::new()) };
            static COMMANDS: RefCell<Vec<(ViewportId, ViewportCommand)>> = const { RefCell::new(Vec::new()) };
            static WORK_AREA: RefCell<Rect> = RefCell::new(Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1032.0)));
            static SAVED_NORMAL: RefCell<HashMap<ViewportId, Rect>> = RefCell::new(HashMap::new());
            static TIME: RefCell<f64> = const { RefCell::new(0.0) };
            static AUTO_ROUTE_FRAME_ONE: RefCell<bool> = const { RefCell::new(false) };
            static ROUTED_SINKS: RefCell<HashMap<ViewportId, craft::ui::runtime::windows::HitSink>> = RefCell::new(HashMap::new());
        }

        pub fn reset() {
            CHILD_EVENTS.with(|e| e.borrow_mut().clear());
            INFOS.with(|i| i.borrow_mut().clear());
            BUILDERS.with(|b| b.borrow_mut().clear());
            CHILDREN.with(|c| c.borrow_mut().clear());
            COMMANDS.with(|c| c.borrow_mut().clear());
            SAVED_NORMAL.with(|s| s.borrow_mut().clear());
            TIME.with(|t| *t.borrow_mut() = 0.0);
            AUTO_ROUTE_FRAME_ONE.with(|f| *f.borrow_mut() = false);
            ROUTED_SINKS.with(|s| s.borrow_mut().clear());
        }

        pub fn set_auto_route_frame_one(on: bool) {
            AUTO_ROUTE_FRAME_ONE.with(|f| *f.borrow_mut() = on);
        }

        pub fn routed_sink(id: ViewportId) -> Option<craft::ui::runtime::windows::HitSink> {
            ROUTED_SINKS.with(|s| s.borrow().get(&id).cloned())
        }

        fn current_time() -> f64 {
            TIME.with(|t| *t.borrow())
        }

        pub fn set_info(id: ViewportId, info: egui::ViewportInfo) {
            if info.maximized != Some(true)
                && let Some(rect) = info.outer_rect.or(info.inner_rect)
            {
                SAVED_NORMAL.with(|s| s.borrow_mut().insert(id, rect));
            }
            INFOS.with(|i| i.borrow_mut().insert(id, info));
        }

        pub fn info(id: ViewportId) -> egui::ViewportInfo {
            INFOS.with(|i| i.borrow().get(&id).cloned().unwrap_or_default())
        }

        fn apply_cmd(id: ViewportId, cmd: &ViewportCommand) {
            let work = WORK_AREA.with(|w| *w.borrow());
            INFOS.with(|infos| {
                let mut infos = infos.borrow_mut();
                let entry = infos.entry(id).or_default();
                match cmd {
                    ViewportCommand::Maximized(true) => {
                        if entry.maximized != Some(true)
                            && let Some(cur) = entry.outer_rect.or(entry.inner_rect)
                        {
                            SAVED_NORMAL.with(|s| s.borrow_mut().insert(id, cur));
                        }
                        entry.maximized = Some(true);
                        entry.inner_rect = Some(work);
                        entry.outer_rect = Some(work);
                    }
                    ViewportCommand::Maximized(false) => {
                        entry.maximized = Some(false);
                        let restored = SAVED_NORMAL
                            .with(|s| s.borrow().get(&id).copied())
                            .unwrap_or_else(|| Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(1100.0, 800.0)));
                        entry.inner_rect = Some(restored);
                        entry.outer_rect = Some(restored);
                    }
                    ViewportCommand::Minimized(v) => {
                        entry.minimized = Some(*v);
                    }
                    ViewportCommand::OuterPosition(pos) => {
                        let size = entry.inner_rect.map_or(Vec2::new(1100.0, 800.0), |r| r.size());
                        let r = Rect::from_min_size(*pos, size);
                        entry.inner_rect = Some(r);
                        entry.outer_rect = Some(r);
                        entry.maximized = Some(false);
                        SAVED_NORMAL.with(|s| s.borrow_mut().insert(id, r));
                    }
                    ViewportCommand::InnerSize(size) => {
                        let min = entry.outer_rect.or(entry.inner_rect).map_or(Pos2::ZERO, |r| r.min);
                        let r = Rect::from_min_size(min, *size);
                        entry.inner_rect = Some(r);
                        entry.outer_rect = Some(r);
                        entry.maximized = Some(false);
                        SAVED_NORMAL.with(|s| s.borrow_mut().insert(id, r));
                    }
                    ViewportCommand::Focus => {
                        for (other, info) in infos.iter_mut() {
                            info.focused = Some(*other == id);
                        }
                    }
                    ViewportCommand::Title(t) => {
                        entry.title = Some(t.clone());
                    }
                    _ => {}
                }
            });
        }

        pub fn renderer(ctx: &egui::Context, viewport: egui::ImmediateViewport<'_>) {
            let id = viewport.ids.this;
            let mut is_first_pass = false;
            let patch_cmds = BUILDERS.with(|builders| {
                let mut builders = builders.borrow_mut();
                match builders.get_mut(&id) {
                    Some(existing) => existing.patch(viewport.builder).0,
                    None => {
                        is_first_pass = true;
                        let pos = viewport.builder.position.unwrap_or(Pos2::new(160.0, 102.0));
                        let size = viewport.builder.inner_size.unwrap_or(Vec2::new(1100.0, 800.0));
                        let rect = Rect::from_min_size(pos, size);
                        let info = egui::ViewportInfo {
                            parent: Some(viewport.ids.parent),
                            title: viewport.builder.title.clone(),
                            inner_rect: Some(rect),
                            outer_rect: Some(rect),
                            maximized: Some(viewport.builder.maximized.unwrap_or(false)),
                            minimized: Some(false),
                            fullscreen: Some(false),
                            focused: Some(viewport.builder.active.unwrap_or(true)),
                            native_pixels_per_point: Some(1.0),
                            ..Default::default()
                        };
                        set_info(id, info);
                        if viewport.builder.active.unwrap_or(true) {
                            apply_cmd(id, &ViewportCommand::Focus);
                        }
                        builders.insert(id, viewport.builder);
                        Vec::new()
                    }
                }
            });
            for cmd in patch_cmds {
                apply_cmd(id, &cmd);
                COMMANDS.with(|c| c.borrow_mut().push((id, cmd)));
            }

            CHILDREN.with(|c| {
                let mut c = c.borrow_mut();
                if !c.contains(&id) {
                    c.push(id);
                }
            });

            let events = CHILD_EVENTS.with(|e| e.borrow_mut().remove(&id).unwrap_or_default());
            let my_info = info(id);
            let size = my_info.inner_rect.map_or(Vec2::new(1100.0, 800.0), |r| r.size());
            let mut input = egui::RawInput {
                viewport_id: id,
                events,
                time: Some(current_time()),
                focused: my_info.focused.unwrap_or(true),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            };
            INFOS.with(|infos| {
                for (vp_id, vp_info) in infos.borrow().iter() {
                    input.viewports.insert(*vp_id, vp_info.clone());
                }
            });
            let mut cb = viewport.viewport_ui_cb;
            let auto_route = is_first_pass && AUTO_ROUTE_FRAME_ONE.with(|f| *f.borrow());
            let mut output = ctx.run_ui(input, |ui| {
                cb(ui);
                // Mirror Windows `craft_ui::runtime::windows::viewport::show_viewport` calling
                // `route_hit_test` at the end of the newly created viewport's Frame 1 pass.
                if auto_route {
                    let sink = WindowHost::of(ui.ctx()).install_hit_sink(id);
                    ROUTED_SINKS.with(|s| s.borrow_mut().insert(id, sink));
                }
            });
            output.textures_delta.clear();
            for (vp_id, vp_out) in &output.viewport_output {
                for cmd in &vp_out.commands {
                    apply_cmd(*vp_id, cmd);
                    COMMANDS.with(|c| c.borrow_mut().push((*vp_id, cmd.clone())));
                }
            }
        }

        pub fn run_frame(
            rig: &mut MultiViewportRig,
            root_events: Vec<egui::Event>,
            child_events: Vec<(ViewportId, Vec<egui::Event>)>,
        ) -> Vec<(ViewportId, ViewportCommand)> {
            use eframe::App as _;
            TIME.with(|t| *t.borrow_mut() += 0.02);
            COMMANDS.with(|c| c.borrow_mut().clear());
            CHILD_EVENTS.with(|e| {
                let mut e = e.borrow_mut();
                e.clear();
                for (id, evs) in child_events {
                    e.insert(id, evs);
                }
            });
            let root_info = info(ViewportId::ROOT);
            let root_size = root_info.inner_rect.map_or(Vec2::new(1200.0, 800.0), |r| r.size());
            let mut input = egui::RawInput {
                viewport_id: ViewportId::ROOT,
                events: root_events,
                time: Some(current_time()),
                focused: root_info.focused.unwrap_or(true),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, root_size)),
                ..Default::default()
            };
            INFOS.with(|infos| {
                for (vp_id, vp_info) in infos.borrow().iter() {
                    input.viewports.insert(*vp_id, vp_info.clone());
                }
            });
            rig.app.raw_input_hook(&rig.ctx, &mut input);
            rig.app.logic(&rig.ctx, &mut rig.frame);
            let mut output = rig.ctx.run_ui(input, |ui| rig.app.ui(ui, &mut rig.frame));
            output.textures_delta.clear();
            let mut cmds = COMMANDS.with(|c| std::mem::take(&mut *c.borrow_mut()));
            for (vp_id, vp_out) in &output.viewport_output {
                for cmd in &vp_out.commands {
                    apply_cmd(*vp_id, cmd);
                    cmds.push((*vp_id, cmd.clone()));
                }
            }
            cmds
        }
    }

    fn build_windows_rig() -> MultiViewportRig {
        use craft::host::target::{Caps, Os, ShellInfo, WindowChrome, WindowInfo, WindowKind};
        use craft::ui::InstallSpec;
        use craft::ui::shell::{Caption, CaptionFamily, Captions, Frame};
        use craft::window::policy::{Decision, Desktop, DesktopKind};
        use craft::window::system::NoWindows;

        multi_vp::reset();
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let shell = ShellInfo::default()
            .os(Os::Windows)
            .caps(Caps::native(Os::Windows))
            .window(WindowInfo::new(WindowKind::Main).chrome(WindowChrome::Integrated));
        let layout = craft::window::Layout { left: vec![], right: vec![Caption::Minimize, Caption::Maximize, Caption::Close] };
        let frame_dec = Frame::Integrated(Captions { family: CaptionFamily::Windows, layout });
        let desktop = Desktop { kind: DesktopKind::Other, ssd: None, gtk_theme: None, icon_theme: None };
        let spec = InstallSpec::new(shell, Arc::new(NoWindows)).frame(Decision { frame: frame_dec, overridden: None, desktop });
        craft::ui::shell::embed::install(&ctx, spec, &crate::fonts::ui_fonts(crate::i18n::Lang::EN)).unwrap();
        egui::Context::set_immediate_viewport_renderer(multi_vp::renderer);

        let mut app = PdfCraftApp::for_unit_tests();
        // Prevent prepare_raw_input from overriding the Windows integrated frame decision on Linux.
        app.applied_title_bar = Some(app.title_bar_choice);

        let root_normal = Rect::from_min_size(Pos2::new(50.0, 50.0), Vec2::new(1200.0, 800.0));
        multi_vp::set_info(
            ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(root_normal),
                outer_rect: Some(root_normal),
                maximized: Some(false),
                minimized: Some(false),
                fullscreen: Some(false),
                focused: Some(true),
                native_pixels_per_point: Some(1.0),
                ..Default::default()
            },
        );
        MultiViewportRig { ctx, app, frame: eframe::Frame::_new_kittest() }
    }

    fn click_maximize_sink(rig: &mut MultiViewportRig, sink: &craft::ui::runtime::windows::HitSink) {
        use craft::ui::shell::Caption;
        use craft::window::native::{CaptionEvent, Hits as _};
        sink.caption(CaptionEvent::Hover(Caption::Maximize));
        multi_vp::run_frame(rig, vec![], vec![]);
        sink.caption(CaptionEvent::Press(Caption::Maximize));
        multi_vp::run_frame(rig, vec![], vec![]);
        sink.caption(CaptionEvent::Release(Caption::Maximize));
        multi_vp::run_frame(rig, vec![], vec![]);
        // Simulate the OS WM_SIZE redraw that updates CaptionRegions at the new window size.
        multi_vp::run_frame(rig, vec![], vec![]);
    }

    fn send_viewport_events(rig: &mut MultiViewportRig, vp: ViewportId, evs: Vec<egui::Event>) {
        if vp == ViewportId::ROOT {
            multi_vp::run_frame(rig, evs, vec![]);
        } else {
            multi_vp::run_frame(rig, vec![], vec![(vp, evs)]);
        }
    }

    fn click_client(rig: &mut MultiViewportRig, vp: ViewportId, pos: Pos2) {
        send_viewport_events(rig, vp, vec![egui::Event::PointerMoved(pos)]);
        send_viewport_events(
            rig,
            vp,
            vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }],
        );
        send_viewport_events(
            rig,
            vp,
            vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }],
        );
        multi_vp::run_frame(rig, vec![], vec![]);
    }

    fn double_click_client(rig: &mut MultiViewportRig, vp: ViewportId, pos: Pos2) {
        send_viewport_events(rig, vp, vec![egui::Event::PointerMoved(pos)]);
        for _ in 0..2 {
            send_viewport_events(
                rig,
                vp,
                vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }],
            );
            send_viewport_events(
                rig,
                vp,
                vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }],
            );
        }
        multi_vp::run_frame(rig, vec![], vec![]);
    }

    fn caption_button_rect(host: &WindowHost, vp: ViewportId, button: craft::ui::shell::Caption) -> Rect {
        host.caption_regions(vp).and_then(|r| r.buttons.iter().find(|(b, _)| *b == button).map(|(_, rect)| *rect)).expect("caption button registered")
    }

    fn uncovered_move_point(host: &WindowHost, vp: ViewportId) -> Pos2 {
        use craft::ui::runtime::windows::WindowHit;
        let regions = host.caption_regions(vp).expect("caption regions published");
        let band = regions.moves[0];
        let y = band.center().y;
        let mut x = band.left() + 8.0;
        while x < band.right() - 8.0 {
            let pt = Pos2::new(x, y);
            if regions.hit(pt) == Some(WindowHit::Move) {
                return pt;
            }
            x += 8.0;
        }
        panic!("no uncovered move point in {band:?}; covers={:?}", regions.covers);
    }

    fn set_pair_focus(focused: ViewportId, unfocused: ViewportId) {
        let mut f = multi_vp::info(focused);
        f.focused = Some(true);
        multi_vp::set_info(focused, f);
        let mut u = multi_vp::info(unfocused);
        u.focused = Some(false);
        multi_vp::set_info(unfocused, u);
    }

    fn open_three_tabs_and_detach_second(rig: &mut MultiViewportRig) -> (TabWindowId, ViewportId) {
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            rig.app.open_bytes(&rig.ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        multi_vp::run_frame(rig, vec![], vec![]);
        let peer_id = rig.app.detach_tab_to_new_window(&rig.ctx, 1, Some(Pos2::new(300.0, 120.0))).unwrap();
        for _ in 0..4 {
            multi_vp::run_frame(rig, vec![], vec![]);
        }
        let peer_vp = rig.app.tab_windows.peer(peer_id).and_then(|p| p.viewport_id).expect("peer viewport opened");
        (peer_id, peer_vp)
    }

    #[test]
    fn single_and_two_window_enlarge_restore_and_double_click() {
        use craft::ui::shell::Caption;
        use craft::window::native::{CaptionEvent, Hits as _};

        let mut rig = build_windows_rig();
        let host = WindowHost::of(&rig.ctx);
        let root_sink = host.install_hit_sink(ViewportId::ROOT);

        // --- Scenario 1: Single window (Home, Enlarge/Restore, BandDouble) ---
        for _ in 0..3 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        click_maximize_sink(&mut rig, &root_sink);
        assert_eq!(multi_vp::info(ViewportId::ROOT).maximized, Some(true), "MAIN Enlarge must maximize");
        click_maximize_sink(&mut rig, &root_sink);
        assert_eq!(multi_vp::info(ViewportId::ROOT).maximized, Some(false), "MAIN Restore must un-maximize");

        let pt = uncovered_move_point(&host, ViewportId::ROOT);
        root_sink.caption(CaptionEvent::BandDouble([pt.x, pt.y]));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(multi_vp::info(ViewportId::ROOT).maximized, Some(true), "MAIN BandDouble must maximize");

        let pt = uncovered_move_point(&host, ViewportId::ROOT);
        root_sink.caption(CaptionEvent::BandDouble([pt.x, pt.y]));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(multi_vp::info(ViewportId::ROOT).maximized, Some(false), "MAIN BandDouble must restore");

        // Maximize MAIN before detaching a tab into Window 2.
        click_maximize_sink(&mut rig, &root_sink);
        assert_eq!(multi_vp::info(ViewportId::ROOT).maximized, Some(true));
        let (_peer_id, peer_vp) = open_three_tabs_and_detach_second(&mut rig);

        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false));
        let peer_rect = multi_vp::info(peer_vp).inner_rect.unwrap();
        assert!(peer_rect.width() < 1920.0 && peer_rect.height() < 1032.0, "detached window must be normal size: {peer_rect:?}");

        // --- Scenario 2a: Detached window WITHOUT HitSink (client clicks & client double-click) ---
        let peer_max_btn = caption_button_rect(&host, peer_vp, Caption::Maximize);
        click_client(&mut rig, peer_vp, peer_max_btn.center());
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "PEER client Enlarge without HitSink must maximize");

        let peer_restore_btn = caption_button_rect(&host, peer_vp, Caption::Maximize);
        click_client(&mut rig, peer_vp, peer_restore_btn.center());
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "PEER client Restore without HitSink must un-maximize");

        let pt = uncovered_move_point(&host, peer_vp);
        double_click_client(&mut rig, peer_vp, pt);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "PEER client title-bar double-click must maximize");
        let peer_restore_btn = caption_button_rect(&host, peer_vp, Caption::Maximize);
        click_client(&mut rig, peer_vp, peer_restore_btn.center());
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false));

        // --- Scenario 2b: Detached window WITH HitSink (Windows subclass) ---
        let peer_sink = host.install_hit_sink(peer_vp);
        multi_vp::run_frame(&mut rig, vec![], vec![]);

        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "PEER HitSink Enlarge must maximize");
        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "PEER HitSink Restore must un-maximize");

        let pt = uncovered_move_point(&host, peer_vp);
        peer_sink.caption(CaptionEvent::BandDouble([pt.x, pt.y]));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "PEER HitSink BandDouble must maximize");

        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "PEER HitSink Restore after double-click must un-maximize");
    }

    #[test]
    fn peer_window_hit_sink_installed_on_frame_one_survives_root_prune() {
        use craft::window::native::{CaptionEvent, Hits as _};

        let mut rig = build_windows_rig();
        let host = WindowHost::of(&rig.ctx);
        multi_vp::set_auto_route_frame_one(true);

        for _ in 0..2 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        let (_peer_id, peer_vp) = open_three_tabs_and_detach_second(&mut rig);
        let frame_one_sink = multi_vp::routed_sink(peer_vp).expect("HitSink installed on Frame 1");

        // On Windows, `win32::ROUTED[hwnd]` permanently holds the `HitSink` installed on Frame 1.
        // If `ROOT`'s Frame 1 `end_pass` prunes `PerViewport::<Record>[peer_vp]`, `frame_one_sink`
        // becomes orphaned: `WM_NCHITTEST` still returns `HTMAXBUTTON` (Snap Layouts shows), while
        // `Enlarge` clicks and first `BandDouble` are swallowed into the orphaned sink!
        click_maximize_sink(&mut rig, &frame_one_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "Frame-1 HitSink Enlarge must maximize detached peer window");

        click_maximize_sink(&mut rig, &frame_one_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "Frame-1 HitSink Restore must un-maximize detached peer window");

        let pt = uncovered_move_point(&host, peer_vp);
        frame_one_sink.caption(CaptionEvent::BandDouble([pt.x, pt.y]));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "Frame-1 HitSink first BandDouble must maximize immediately");

        let pt = uncovered_move_point(&host, peer_vp);
        frame_one_sink.caption(CaptionEvent::BandDouble([pt.x, pt.y]));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "Frame-1 HitSink second BandDouble must restore immediately");

        // Enlarge must still work immediately after restoring.
        click_maximize_sink(&mut rig, &frame_one_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "Frame-1 HitSink Enlarge after Restore must maximize");

        // Detach another tab into Window 3: its Frame-1 HitSink must also survive ROOT's end_pass.
        let c_idx = rig.app.views.iter().position(|v| rig.app.session.get(v.id).is_some_and(|d| d.name == "c.pdf")).unwrap();
        let peer2_id = rig.app.detach_tab_to_new_window(&rig.ctx, c_idx, Some(Pos2::new(420.0, 180.0))).unwrap();
        for _ in 0..3 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        let peer2_vp = rig.app.tab_windows.peer(peer2_id).and_then(|p| p.viewport_id).expect("peer2 viewport opened");
        let peer2_sink = multi_vp::routed_sink(peer2_vp).expect("Window 3 HitSink installed on Frame 1");
        click_maximize_sink(&mut rig, &peer2_sink);
        assert_eq!(multi_vp::info(peer2_vp).maximized, Some(true), "Window 3 Frame-1 HitSink Enlarge must maximize");
        click_maximize_sink(&mut rig, &peer2_sink);
        assert_eq!(multi_vp::info(peer2_vp).maximized, Some(false), "Window 3 Frame-1 HitSink Restore must un-maximize");
    }

    #[test]
    fn multi_window_focus_switching_window_three_and_close_scenarios() {
        use craft::ui::shell::Caption;

        let mut rig = build_windows_rig();
        let host = WindowHost::of(&rig.ctx);
        for _ in 0..2 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        let (peer_id, peer_vp) = open_three_tabs_and_detach_second(&mut rig);
        let peer_sink = host.install_hit_sink(peer_vp);
        multi_vp::run_frame(&mut rig, vec![], vec![]);

        // --- Scenario 3: Focus switching, independent tab opens, unfocused Enlarge, Window 3 ---
        set_pair_focus(ViewportId::ROOT, peer_vp);
        multi_vp::run_frame(&mut rig, vec![egui::Event::WindowFocused(true)], vec![]);
        assert_eq!(rig.app.focused_window(), TabWindowId::MAIN, "MAIN must gain focus without peer sizing pass stealing it back");
        rig.app.open_bytes(&rig.ctx, "d.pdf", None, FIXTURE.to_vec()).unwrap();
        assert_eq!(tab_names(&rig.app, TabWindowId::MAIN), vec!["a.pdf", "c.pdf", "d.pdf"]);
        assert_eq!(tab_names(&rig.app, peer_id), vec!["b.pdf"]);

        // Click Enlarge on UNFOCUSED PEER while MAIN is focused.
        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "unfocused PEER Enlarge must maximize");
        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false));

        // Focus PEER, open e.pdf -> lands in PEER, then detach e.pdf into Window 3.
        set_pair_focus(peer_vp, ViewportId::ROOT);
        multi_vp::run_frame(&mut rig, vec![], vec![(peer_vp, vec![egui::Event::WindowFocused(true)])]);
        assert_eq!(rig.app.focused_window(), peer_id);
        rig.app.open_bytes(&rig.ctx, "e.pdf", None, FIXTURE.to_vec()).unwrap();
        assert_eq!(tab_names(&rig.app, peer_id), vec!["b.pdf", "e.pdf"]);

        let e_idx = rig.app.views.iter().position(|v| rig.app.session.get(v.id).is_some_and(|d| d.name == "e.pdf")).unwrap();
        let peer2_id = rig.app.detach_tab_to_new_window(&rig.ctx, e_idx, Some(Pos2::new(420.0, 180.0))).unwrap();
        for _ in 0..3 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        let peer2_vp = rig.app.tab_windows.peer(peer2_id).and_then(|p| p.viewport_id).expect("peer2 viewport opened");
        let peer2_sink = host.install_hit_sink(peer2_vp);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        click_maximize_sink(&mut rig, &peer2_sink);
        assert_eq!(multi_vp::info(peer2_vp).maximized, Some(true), "Window 3 Enlarge must maximize");
        click_maximize_sink(&mut rig, &peer2_sink);
        assert_eq!(multi_vp::info(peer2_vp).maximized, Some(false), "Window 3 Restore must un-maximize");

        // Move e.pdf back from Window 3 into PEER -> Window 3 auto-closes.
        let e_idx = rig.app.views.iter().position(|v| rig.app.session.get(v.id).is_some_and(|d| d.name == "e.pdf")).unwrap();
        rig.app.move_tab_to_window_at(&rig.ctx, e_idx, peer_id, Place::Main, 1).unwrap();
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(rig.app.window_count(), 2, "empty Window 3 must auto-close after moving its last tab");
        assert_eq!(tab_names(&rig.app, peer_id), vec!["b.pdf", "e.pdf"]);

        // Minimize button on PEER works via client click.
        let min_rect = caption_button_rect(&host, peer_vp, Caption::Minimize);
        click_client(&mut rig, peer_vp, min_rect.center());
        assert_eq!(multi_vp::info(peer_vp).minimized, Some(true), "PEER Minimize button must minimize");
        let mut p = multi_vp::info(peer_vp);
        p.minimized = Some(false);
        multi_vp::set_info(peer_vp, p);
        multi_vp::run_frame(&mut rig, vec![], vec![]);

        // --- Scenario 4: Dirty close guard in PEER holds PEER open while clean MAIN stays untouched ---
        let b_idx = rig.app.views.iter().position(|v| v.pane.window == peer_id).unwrap();
        rig.app.focus_tab(&rig.ctx, b_idx);
        assert!(rig.app.apply_edit(&rig.ctx, pdfcraft_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        let close_btn = caption_button_rect(&host, peer_vp, Caption::Close);
        click_client(&mut rig, peer_vp, close_btn.center());
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert_eq!(rig.app.window_count(), 2, "dirty PEER must stay open while asking about unsaved changes");
        assert!(rig.app.dialogs.is_open::<UnsavedChangesDialog>(), "unsaved-changes dialog must open for dirty PEER");
        let dialog_id = rig.app.close_guard_dialog.expect("close_guard_dialog recorded");
        assert!(rig.app.dialogs.cancel_by_id(&rig.ctx, dialog_id));
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert!(rig.app.close_guard.is_none(), "cancelling the dialog must end the close guard");
        assert!(!rig.app.dialogs.is_open::<UnsavedChangesDialog>());
        rig.app.undo(&rig.ctx);
        multi_vp::run_frame(&mut rig, vec![], vec![]);

        // --- Scenario 5: Close MAIN while PEER stays open, then Enlarge/Restore on sole PEER ---
        rig.app.request_close_window(&rig.ctx, TabWindowId::MAIN);
        for _ in 0..3 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }
        assert!(rig.app.tab_windows.main_hidden);
        assert_eq!(rig.app.window_count(), 1);
        assert_eq!(rig.app.focused_window(), peer_id);

        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(true), "sole PEER Enlarge must maximize");
        click_maximize_sink(&mut rig, &peer_sink);
        assert_eq!(multi_vp::info(peer_vp).maximized, Some(false), "sole PEER Restore must un-maximize");
    }

    #[test]
    fn focused_peer_window_commands_act_on_peer_not_main() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        for name in ["a.pdf", "b.pdf", "c.pdf", "d.pdf"] {
            app.open_bytes(&ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        // Open Combine files in MAIN so we can verify Ctrl+Tab in PEER ignores it.
        app.combine_tab.open = true;

        // Detach b.pdf into Window 2, then move c.pdf into Window 2 (MAIN: a, d; PEER: b, c).
        let peer_id = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        let c_idx = app.views.iter().position(|v| app.session.get(v.id).is_some_and(|d| d.name == "c.pdf")).unwrap();
        app.move_tab_to_window_at(&ctx, c_idx, peer_id, Place::Main, 1).unwrap();
        assert_eq!(app.focused_window(), peer_id);

        // `view.full_screen` while PEER is focused must toggle PEER's screen_mode, not MAIN's.
        assert_eq!(app.screen_mode, ScreenMode::Standard);
        assert_eq!(app.tab_windows.peer(peer_id).unwrap().screen_mode, ScreenMode::Standard);
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.full_screen");
        });
        assert_eq!(app.screen_mode, ScreenMode::Standard, "MAIN screen_mode must remain Standard");
        assert_eq!(app.tab_windows.peer(peer_id).unwrap().screen_mode, ScreenMode::FullScreen, "PEER must enter FullScreen");

        // Exit FullScreen on PEER.
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.full_screen");
        });
        assert_eq!(app.tab_windows.peer(peer_id).unwrap().screen_mode, ScreenMode::Standard);

        // `view.split` while PEER is focused must split PEER, not MAIN.
        assert!(app.panes.split.is_none());
        assert!(app.tab_windows.peer(peer_id).unwrap().split.is_none());
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.split");
        });
        assert!(app.panes.split.is_none(), "MAIN must remain unsplit");
        assert!(app.tab_windows.peer(peer_id).unwrap().split.is_some(), "PEER must be split");
        // Unsplit PEER cleanly before testing next_tab.
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.split");
        });
        assert!(app.tab_windows.peer(peer_id).unwrap().split.is_none());

        // `view.next_tab` in PEER must cycle only between b.pdf and c.pdf, never opening MAIN's Combine tab.
        let active_name = |app: &PdfCraftApp| app.active.and_then(|i| app.views.get(i)).and_then(|v| app.session.get(v.id)).map(|d| d.name.clone());
        let first = active_name(&app);
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.next_tab");
        });
        let second = active_name(&app);
        assert_ne!(first, second, "next_tab must advance inside PEER");
        assert!(!app.combine_tab.focused, "PEER next_tab must never focus MAIN's Combine tab");
        app.with_focused_window_state(|app| {
            app.run_command(&ctx, "view.next_tab");
        });
        assert_eq!(active_name(&app), first, "next_tab must wrap back inside PEER without visiting Combine");
        assert!(!app.combine_tab.focused);
    }

    #[test]
    fn visible_front_views_stay_unblocked_across_two_windows() {
        let mut rig = build_windows_rig();
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            rig.app.open_bytes(&rig.ctx, name, None, FIXTURE.to_vec()).unwrap();
        }
        let peer_id = rig.app.detach_tab_to_new_window(&rig.ctx, 1, None).unwrap();
        for _ in 0..3 {
            multi_vp::run_frame(&mut rig, vec![], vec![]);
        }

        // MAIN has a.pdf + c.pdf (c.pdf front); PEER has b.pdf (front).
        // Both visible front tabs must be unblocked while PEER has OS focus; background tab a.pdf stays blocked.
        let idx_of = |app: &PdfCraftApp, name: &str| app.views.iter().position(|v| app.session.get(v.id).is_some_and(|d| d.name == name)).unwrap();
        assert!(rig.app.views[idx_of(&rig.app, "a.pdf")].session.objects.is_input_blocked(), "background tab in MAIN must be blocked");
        assert!(!rig.app.views[idx_of(&rig.app, "c.pdf")].session.objects.is_input_blocked(), "visible front tab in MAIN must stay unblocked");
        assert!(!rig.app.views[idx_of(&rig.app, "b.pdf")].session.objects.is_input_blocked(), "visible front tab in PEER must stay unblocked");

        // Opening the command palette blocks all windows' object input and renders only in the focused window.
        rig.app.palette_open = true;
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert!(rig.app.views[idx_of(&rig.app, "c.pdf")].session.objects.is_input_blocked());
        assert!(rig.app.views[idx_of(&rig.app, "b.pdf")].session.objects.is_input_blocked());
        rig.app.palette_open = false;

        // When neither window has OS focus, all views become blocked.
        let peer_vp = rig.app.tab_windows.peer(peer_id).and_then(|p| p.viewport_id).unwrap();
        for vp in [ViewportId::ROOT, peer_vp] {
            let mut info = multi_vp::info(vp);
            info.focused = Some(false);
            multi_vp::set_info(vp, info);
        }
        multi_vp::run_frame(&mut rig, vec![egui::Event::WindowFocused(false)], vec![(peer_vp, vec![egui::Event::WindowFocused(false)])]);
        // `logic()` runs before `run_ui()` processes `WindowFocused(false)`, so run one more frame to observe it.
        multi_vp::run_frame(&mut rig, vec![], vec![]);
        assert!(rig.app.views[idx_of(&rig.app, "c.pdf")].session.objects.is_input_blocked());
        assert!(rig.app.views[idx_of(&rig.app, "b.pdf")].session.objects.is_input_blocked());
    }

    #[test]
    fn asking_tab_prefers_closing_window_and_cancelled_picker_clears_open_target() {
        let mut app = PdfCraftApp::for_unit_tests();
        let ctx = egui::Context::default();
        app.open_bytes(&ctx, "shared.pdf", None, FIXTURE.to_vec()).unwrap();
        let doc_id = app.views[0].id;
        // Duplicate into a second tab and detach the twin into Window 2.
        app.duplicate_tab(0);
        let peer_id = app.detach_tab_to_new_window(&ctx, 1, None).unwrap();
        let main_idx = app.tabs_in_window(TabWindowId::MAIN)[0];
        let peer_idx = app.tabs_in_window(peer_id)[0];

        // Even if MAIN's twin is active, closing PEER resolves asking_tab to PEER's tab.
        app.active = Some(main_idx);
        app.tab_windows.closing_window = Some(peer_id);
        assert_eq!(app.asking_tab(doc_id), Some(peer_idx));
        app.tab_windows.closing_window = None;

        // Cancelling a file picker after clicking + Open in PEER clears open_target so later opens
        // follow the focused window rather than sticking to PEER.
        app.set_open_target_window(peer_id);
        app.open_dialog();
        app.process_picks(&ctx);
        assert_eq!(app.tab_windows.open_target, None);
    }
}
