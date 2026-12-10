//! Bounded, sliding-window directory & drive tree. Streams all drives and VFS folders.
use crate::{
    canvas::GuiCanvas,
    drive_manager::{Drive, DriveFs, DriveManager},
    partitions::{self, Code, Partition, CODE_LEN},
    ps2::InputEvent,
    vfs::{NodeId, Vfs},
};

const CAP: usize = 48;
const BLOCK: usize = 24;
const ROW_H: usize = 24;

pub fn width(window_width: usize) -> usize {
    190.min(window_width.saturating_sub(360))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DriveRef {
    pub disk_index: u8,
    code_len: u8,
    code_bytes: [u8; CODE_LEN],
    pub start: u64,
    pub sectors: u64,
    pub kind: u8,
}

impl DriveRef {
    fn from_drive(d: Drive) -> Self {
        let mut code_bytes = [0u8; CODE_LEN];
        let text = d.code.text().as_bytes();
        let len = text.len().min(CODE_LEN);
        code_bytes[..len].copy_from_slice(&text[..len]);
        Self {
            disk_index: d.disk.index(),
            code_len: len as u8,
            code_bytes,
            start: d.partition.start,
            sectors: d.partition.sectors,
            kind: d.partition.kind,
        }
    }

    pub fn code_str(&self) -> &str {
        core::str::from_utf8(&self.code_bytes[..self.code_len as usize]).unwrap_or("?")
    }

    pub fn to_drive(&self, drives: &DriveManager) -> Option<Drive> {
        let disk = drives.disk_by_index(self.disk_index)?;
        let code = Code::parse(self.code_str()).ok()?;
        Some(Drive {
            disk,
            partition: Partition {
                start: self.start,
                sectors: self.sectors,
                kind: self.kind,
            },
            code,
            fs: DriveFs::from_kind(self.kind),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    MySystem,
    DriveList,
    Network,
    NetInfo(u8),
    Peer(u8),
    Node(NodeId),
    Unmounted(DriveRef),
}

#[derive(Clone, Copy)]
struct Row {
    kind: RowKind,
    depth: u8,
}

const EMPTY: Row = Row {
    kind: RowKind::MySystem,
    depth: 0,
};

pub enum Action {
    None,
    Consumed,
    Disks,
    Network(Option<u8>),
    OpenPeer(u8),
    Open(NodeId),
    OpenDrive(DriveRef),
    ExpandDrive(DriveRef),
    ContextNode(NodeId, usize, usize),
    ContextDrive(DriveRef, usize, usize),
    ContextPeer(u8, usize, usize),
}

pub struct DirectoryTree {
    rows: [Row; CAP],
    len: usize,
    window_start: usize,
    total: usize,
    expanded: [NodeId; 32],
    expanded_count: usize,
    my_system_open: bool,
    drive_list_open: bool,
    network_open: bool,
    disks_focus_drives: bool,
    active_network: bool,
    start: usize,
    hovered: Option<usize>,
    pane_hovered: bool,
    scroll: crate::scrollbar::ScrollState,
    last_peer_click: Option<u8>,
    last_selected: Option<Option<NodeId>>,
    last_vfs_gen: u64,
    last_drive_epoch: u64,
    last_net_gen: u64,
    dirty: bool,
    error: Option<&'static str>,
}

impl DirectoryTree {
    pub const fn new() -> Self {
        Self {
            rows: [EMPTY; CAP],
            len: 0,
            window_start: 0,
            total: 0,
            expanded: [NodeId::ROOT; 32],
            expanded_count: 0,
            my_system_open: true,
            drive_list_open: true,
            network_open: true,
            disks_focus_drives: false,
            active_network: false,
            start: 0,
            hovered: None,
            pane_hovered: false,
            scroll: crate::scrollbar::ScrollState::new(),
            last_peer_click: None,
            last_selected: None,
            last_vfs_gen: 0,
            last_drive_epoch: 0,
            last_net_gen: 0,
            dirty: true,
            error: None,
        }
    }

    pub fn set_active_network(&mut self, active: bool) {
        self.active_network = active;
    }

    pub fn pointer_up(&mut self) {
        self.scroll.on_up();
    }

    pub fn clear_hover(&mut self) -> bool {
        let mut changed = self.scroll.clear_hover();
        if self.hovered.is_some() || self.pane_hovered {
            self.hovered = None;
            self.pane_hovered = false;
            changed = true;
        }
        changed
    }

    pub fn poll_hover(&mut self, win_h: usize) -> bool {
        let rows = Self::page_rows(win_h);
        if let Some(next) = self.scroll.poll_hover(self.start, self.total, rows) {
            self.start = next;
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn pointer_move(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) -> bool {
        let width = width(w);
        if width == 0 {
            return false;
        }
        let rows = Self::page_rows(h);
        let in_pane = (x + 14..x + 14 + width).contains(&mx)
            && (y + 112..y + h - 48).contains(&my);
        let sb_x = x + 14 + width.saturating_sub(15);
        let (moved, hover_changed) =
            self.scroll
                .on_move(mx, my, sb_x, y + 114, h.saturating_sub(188), self.start, self.total, rows);
        if let Some(next) = moved {
            self.start = next;
            self.pane_hovered = in_pane;
            self.dirty = true;
            return true;
        }
        if self.scroll.dragging {
            let pane_changed = self.pane_hovered != in_pane;
            self.pane_hovered = in_pane;
            return pane_changed || hover_changed;
        }
        let hovered = if (x + 14..sb_x).contains(&mx)
            && (y + 116..y + 116 + rows * ROW_H).contains(&my)
        {
            let global_idx = self.start + (my - (y + 116)) / ROW_H;
            (global_idx < self.total).then_some(global_idx)
        } else {
            None
        };
        let changed = self.hovered != hovered || self.pane_hovered != in_pane || hover_changed;
        self.hovered = hovered;
        self.pane_hovered = in_pane;
        changed
    }

    fn expanded(&self, id: NodeId) -> bool {
        self.expanded[..self.expanded_count].contains(&id)
    }

    pub fn expand_node(&mut self, id: NodeId) {
        if !self.expanded(id) {
            if self.expanded_count == self.expanded.len() {
                self.expanded.copy_within(1.., 0);
                self.expanded_count -= 1;
            }
            self.expanded[self.expanded_count] = id;
            self.expanded_count += 1;
        }
        self.dirty = true;
    }

    fn page_rows(height: usize) -> usize {
        (height.saturating_sub(192) / ROW_H).max(1)
    }

    pub fn scroll(&mut self, delta: i8, win_h: usize) {
        let rows = Self::page_rows(win_h);
        self.start = crate::scrollbar::wheel(self.start, delta, self.total, rows);
        self.dirty = true;
    }

    pub fn refresh(
        &mut self,
        fs: &mut Vfs,
        drives: &mut DriveManager,
        selected: Option<NodeId>,
        win_h: usize,
    ) {
        drives.sync_epoch();
        let vfs_gen = fs.tree_generation();
        let drv_epoch = partitions::drive_epoch();
        let net_gen = crate::network::generation();
        let selected_changed = self.last_selected != Some(selected);
        let page = Self::page_rows(win_h);
        let outside_window =
            self.start < self.window_start || self.start + page > self.window_start + CAP;

        if !self.dirty
            && !selected_changed
            && !outside_window
            && self.last_vfs_gen == vfs_gen
            && self.last_drive_epoch == drv_epoch
            && self.last_net_gen == net_gen
        {
            return;
        }

        // Prune invalidated handles.
        let mut n = 0;
        for i in 0..self.expanded_count {
            if fs.stat(self.expanded[i]).is_ok_and(|m| m.is_dir) {
                self.expanded[n] = self.expanded[i];
                n += 1;
            }
        }
        self.expanded_count = n;

        // Always keep Root expanded initially when first constructed.
        if self.last_selected.is_none() {
            self.expand_node(NodeId::ROOT);
        }

        if selected_changed {
            self.last_selected = Some(selected);
            if let Some(mut node) = selected {
                let mut root = node;
                for _ in 0..128 {
                    self.expand_node(node);
                    if fs.is_root(node) {
                        root = node;
                        break;
                    }
                    let Ok(parent) = fs.parent(node) else {
                        break;
                    };
                    node = parent;
                }
                if root == NodeId::ROOT {
                    self.my_system_open = true;
                } else {
                    self.drive_list_open = true;
                }
            }
        }

        let target_pos = self.rebuild_pass(fs, drives, selected);
        if selected_changed {
            if let Some(pos) = target_pos {
                if pos < self.start || pos >= self.start + page {
                    self.start = pos.saturating_sub(page / 2);
                    let _ = self.rebuild_pass(fs, drives, selected);
                }
            }
        }
        if self.start >= self.total && self.total > 0 {
            self.start = self.total.saturating_sub(page);
            let _ = self.rebuild_pass(fs, drives, selected);
        }

        self.last_vfs_gen = fs.tree_generation();
        self.last_drive_epoch = partitions::drive_epoch();
        self.last_net_gen = crate::network::generation();
        self.dirty = false;
    }

    fn rebuild_pass(
        &mut self,
        fs: &mut Vfs,
        drives: &DriveManager,
        selected: Option<NodeId>,
    ) -> Option<usize> {
        self.error = None;
        self.window_start = (self.start / BLOCK) * BLOCK;
        self.len = 0;
        let win_start = self.window_start;
        let mut total = 0usize;
        let mut found_selected = None;

        let mut emit = |rows: &mut [Row; CAP], len: &mut usize, row: Row| {
            if let (Some(sel), RowKind::Node(id)) = (selected, row.kind) {
                if sel == id {
                    found_selected = Some(total);
                }
            }
            if total >= win_start && total - win_start < CAP {
                rows[total - win_start] = row;
                *len += 1;
            }
            total += 1;
        };

        // Branch 1: My System (RAMFS Root & subdirectories)
        emit(
            &mut self.rows,
            &mut self.len,
            Row {
                kind: RowKind::MySystem,
                depth: 0,
            },
        );
        if self.my_system_open {
            Self::walk_vfs_node(
                fs,
                &self.expanded[..self.expanded_count],
                NodeId::ROOT,
                1,
                &mut self.error,
                &mut |row| emit(&mut self.rows, &mut self.len, row),
            );
        }

        // Branch 2: Drive List (peer to My System, lists all drives in the system immediately)
        emit(
            &mut self.rows,
            &mut self.len,
            Row {
                kind: RowKind::DriveList,
                depth: 0,
            },
        );
        if self.drive_list_open {
            if let Err(err) = drives.visit_all(|drive| {
                if let Some(root_id) = fs.mounted_by_key(drive.disk, drive.partition.start) {
                    Self::walk_vfs_node(
                        fs,
                        &self.expanded[..self.expanded_count],
                        root_id,
                        1,
                        &mut self.error,
                        &mut |row| emit(&mut self.rows, &mut self.len, row),
                    );
                } else {
                    emit(
                        &mut self.rows,
                        &mut self.len,
                        Row {
                            kind: RowKind::Unmounted(DriveRef::from_drive(drive)),
                            depth: 1,
                        },
                    );
                }
                Ok(())
            }) {
                self.error = Some(err);
            }
        }

        // Branch 3: My Network (placed below Drive List; displays computer names only).
        emit(
            &mut self.rows,
            &mut self.len,
            Row {
                kind: RowKind::Network,
                depth: 0,
            },
        );
        if self.network_open {
            emit(
                &mut self.rows,
                &mut self.len,
                Row {
                    kind: RowKind::NetInfo(0),
                    depth: 1,
                },
            );
            let mut peers = [([0; 32], [0u8; 4]); crate::network::MAX_PEERS];
            let count = crate::network::peers(&mut peers);
            for i in 0..count {
                emit(
                    &mut self.rows,
                    &mut self.len,
                    Row {
                        kind: RowKind::Peer(i as u8),
                        depth: 1,
                    },
                );
            }
        }

        self.total = total;
        found_selected
    }

    fn walk_vfs_node(
        fs: &mut Vfs,
        expanded: &[NodeId],
        root: NodeId,
        root_depth: u8,
        error: &mut Option<&'static str>,
        emit: &mut dyn FnMut(Row),
    ) {
        // 16 phần tử là đủ cho sidebar (đóng khung ở depth < 12 và số hàng
        // hiển thị có hạn); guard `sp < stack.len()` bên dưới chặn tràn.
        let mut stack = [(NodeId::ROOT, 0u8); 16];
        let mut sp = 1usize;
        stack[0] = (root, root_depth);

        while sp > 0 {
            sp -= 1;
            let (node, depth) = stack[sp];
            emit(Row {
                kind: RowKind::Node(node),
                depth,
            });
            if expanded.contains(&node) && depth < 12 {
                let mut children = [NodeId::ROOT; 16];
                let mut count = 0usize;
                if let Err(err) = fs.visit_dir(node, &mut |entry| {
                    if entry.metadata.is_dir && count < children.len() {
                        children[count] = entry.id;
                        count += 1;
                    }
                    Ok(())
                }) {
                    *error = Some(err);
                }
                for &child in children[..count].iter().rev() {
                    if sp < stack.len() {
                        stack[sp] = (child, depth + 1);
                        sp += 1;
                    }
                }
            }
        }
    }

    pub fn handle(&mut self, event: InputEvent, x: usize, y: usize, w: usize, h: usize) -> Action {
        let (mx, my, is_right) = match event {
            InputEvent::MouseLeftUp(_, _) => {
                self.scroll.on_up();
                return Action::None;
            }
            InputEvent::MouseLeftClick(mx, my) => (mx, my, false),
            InputEvent::MouseRightClick(mx, my) => (mx, my, true),
            _ => return Action::None,
        };
        let width = width(w);
        if width == 0
            || !(x + 14..x + 14 + width).contains(&mx)
            || !(y + 112..y + h - 48).contains(&my)
        {
            if !is_right {
                self.last_peer_click = None;
            }
            return Action::None;
        }
        let rows = Self::page_rows(h);
        if is_right {
            let sb_x = x + 14 + width.saturating_sub(15);
            if mx >= sb_x || my < y + 116 || my >= y + h - 76 {
                return Action::Consumed;
            }
            let visible = (my - (y + 116)) / ROW_H;
            let global_idx = self.start + visible;
            if visible >= rows || global_idx >= self.total || global_idx < self.window_start {
                return Action::Consumed;
            }
            let local_idx = global_idx - self.window_start;
            if local_idx >= self.len {
                return Action::Consumed;
            }
            return match self.rows[local_idx].kind {
                RowKind::Node(id) => Action::ContextNode(id, mx, my),
                RowKind::Unmounted(dref) => Action::ContextDrive(dref, mx, my),
                RowKind::Peer(idx) => Action::ContextPeer(idx, mx, my),
                _ => Action::Consumed,
            };
        }
        let sb_x = x + 14 + width.saturating_sub(15);
        if let Some(next) =
            self.scroll
                .on_click(mx, my, sb_x, y + 114, h.saturating_sub(188), self.start, self.total, rows)
        {
            self.start = next;
            self.hovered = None;
            self.last_peer_click = None;
            self.dirty = true;
            return Action::Consumed;
        }
        if my >= y + h - 76 {
            if mx < x + 14 + width / 2 {
                self.start = self.start.saturating_sub(rows);
            } else if self.total > rows {
                self.start = (self.start + rows).min(self.total - rows);
            }
            self.dirty = true;
            return Action::Consumed;
        }
        if my < y + 116 {
            return Action::Consumed;
        }
        let visible = (my - (y + 116)) / ROW_H;
        let global_idx = self.start + visible;
        if visible >= rows || global_idx >= self.total || global_idx < self.window_start {
            return Action::Consumed;
        }
        let local_idx = global_idx - self.window_start;
        if local_idx >= self.len {
            return Action::Consumed;
        }
        let row = self.rows[local_idx];
        let indent = row.depth.min(7) as usize * 10;
        let on_toggle = mx < x + 14 + indent + 24;

        if !matches!(row.kind, RowKind::Peer(_)) {
            self.last_peer_click = None;
        }
        match row.kind {
            RowKind::MySystem => {
                if on_toggle {
                    self.my_system_open = !self.my_system_open;
                    self.dirty = true;
                    Action::Consumed
                } else {
                    self.disks_focus_drives = false;
                    self.active_network = false;
                    Action::Disks
                }
            }
            RowKind::DriveList => {
                if on_toggle {
                    self.drive_list_open = !self.drive_list_open;
                    self.dirty = true;
                    Action::Consumed
                } else {
                    self.disks_focus_drives = true;
                    self.active_network = false;
                    Action::Disks
                }
            }
            RowKind::Network => {
                crate::network::refresh_discovery();
                if on_toggle {
                    self.network_open = !self.network_open;
                    self.dirty = true;
                    Action::Consumed
                } else {
                    self.network_open = true;
                    self.active_network = true;
                    self.dirty = true;
                    Action::Network(None)
                }
            }
            RowKind::NetInfo(_) => {
                self.active_network = true;
                Action::Network(None)
            }
            RowKind::Peer(idx) => {
                self.active_network = true;
                if self.last_peer_click == Some(idx) {
                    self.last_peer_click = None;
                    Action::OpenPeer(idx)
                } else {
                    self.last_peer_click = Some(idx);
                    Action::Network(Some(idx))
                }
            }
            RowKind::Node(id) => {
                if on_toggle {
                    if let Some(pos) = self.expanded[..self.expanded_count]
                        .iter()
                        .position(|&x| x == id)
                    {
                        self.expanded_count -= 1;
                        self.expanded[pos] = self.expanded[self.expanded_count];
                        self.dirty = true;
                    } else {
                        self.expand_node(id);
                    }
                    Action::Consumed
                } else {
                    Action::Open(id)
                }
            }
            RowKind::Unmounted(dref) => {
                if on_toggle {
                    Action::ExpandDrive(dref)
                } else {
                    Action::OpenDrive(dref)
                }
            }
        }
    }

    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        fs: &Vfs,
        selected: Option<NodeId>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) {
        let width = width(w);
        if width == 0 {
            return;
        }
        let x = x + 14;
        let top = y + 112;
        let bg = crate::theme::SURFACE_COOL;
        let ink = crate::theme::NEUTRAL_700;
        let branch_fg = crate::theme::ACCENT_STRONG;
        let hi = crate::theme::SELECTION_SOFT;

        let border_fg = if self.pane_hovered || self.scroll.active() {
            crate::theme::BLUE_500
        } else {
            crate::theme::NEUTRAL_300
        };
        canvas.fill_rect(x, top, width, h - 160, bg);
        canvas.draw_border(x, top, width, h - 160, border_fg);

        let rows = Self::page_rows(h);
        for vis in 0..rows {
            let global_idx = self.start + vis;
            if global_idx >= self.total || global_idx < self.window_start {
                break;
            }
            let local_idx = global_idx - self.window_start;
            if local_idx >= self.len {
                break;
            }
            let row = self.rows[local_idx];
            let ry = y + 116 + vis * ROW_H;
            let is_sel = match row.kind {
                RowKind::MySystem => selected.is_none() && !self.disks_focus_drives && !self.active_network,
                RowKind::DriveList => selected.is_none() && self.disks_focus_drives && !self.active_network,
                RowKind::Network => selected.is_none() && self.active_network,
                RowKind::NetInfo(_) | RowKind::Peer(_) => false,
                RowKind::Node(id) => selected == Some(id),
                RowKind::Unmounted(_) => false,
            };
            let row_bg = if is_sel {
                hi
            } else if self.hovered == Some(global_idx) {
                crate::theme::ACCENT_SUBTLE
            } else {
                bg
            };
            canvas.fill_rect(x + 2, ry, width.saturating_sub(16), ROW_H - 1, row_bg);

            let indent = row.depth.min(7) as usize * 10;
            let is_open = match row.kind {
                RowKind::MySystem => self.my_system_open,
                RowKind::DriveList => self.drive_list_open,
                RowKind::Network => self.network_open,
                RowKind::NetInfo(_) | RowKind::Peer(_) => false,
                RowKind::Node(id) => self.expanded(id),
                RowKind::Unmounted(_) => false,
            };
            canvas.draw_text(
                x + 8 + indent,
                ry + 3,
                if is_open { "-" } else { "+" },
                ink,
                row_bg,
            );

            let max_chars = width.saturating_sub(indent + 40) / 7;
            match row.kind {
                RowKind::MySystem => {
                    let s = Self::clip(crate::i18n::tr("Máy tính"), max_chars);
                    canvas.draw_text(x + 24 + indent, ry + 3, s, branch_fg, row_bg);
                }
                RowKind::DriveList => {
                    let s = Self::clip(crate::i18n::tr("Danh sách ổ đĩa"), max_chars);
                    canvas.draw_text(x + 24 + indent, ry + 3, s, branch_fg, row_bg);
                }
                RowKind::Network => {
                    let s = Self::clip(crate::i18n::tr("Mạng nội bộ"), max_chars);
                    canvas.draw_text(x + 24 + indent, ry + 3, s, branch_fg, row_bg);
                }
                RowKind::NetInfo(0) => {
                    let mut buf = [0u8; 40];
                    let n = crate::netwire::write_display_name(&mut buf);
                    let s = core::str::from_utf8(&buf[..n]).unwrap_or("[Easy OS]");
                    let mut label = [0u8; 40];
                    let s = Self::clip_computer(s, max_chars, &mut label);
                    canvas.draw_text(x + 24 + indent, ry + 3, s, ink, row_bg);
                }
                RowKind::NetInfo(_) => {
                    let mut buf = [0u8; 48];
                    let text = crate::network::summary(&mut buf);
                    let s = text.map_or(crate::i18n::tr("Mạng: chưa kết nối"), |(s, _)| s);
                    canvas.draw_text(x + 24 + indent, ry + 3, Self::clip(s, max_chars), ink, row_bg);
                }
                RowKind::Peer(i) => {
                    let mut buf = [([0; 32], [0u8; 4]); crate::network::MAX_PEERS];
                    let count = crate::network::peers(&mut buf);
                    if (i as usize) < count {
                        let name = buf[i as usize].0;
                        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                        let mut label = [0u8; 34];
                        label[0] = b'[';
                        label[1..1+end].copy_from_slice(&name[..end]);
                        label[end+1] = b']';
                        let s = core::str::from_utf8(&label[..end+2]).unwrap_or("[?]");
                        let mut clipped = [0u8; 40];
                        let s = Self::clip_computer(s, max_chars, &mut clipped);
                        canvas.draw_text(x + 24 + indent, ry + 3, s, ink, row_bg);
                    }
                }
                RowKind::Node(id) => {
                    if let Ok(meta) = fs.stat(id) {
                        let s = Self::clip(meta.name.text(), max_chars);
                        canvas.draw_text(x + 24 + indent, ry + 3, s, ink, row_bg);
                    }
                }
                RowKind::Unmounted(dref) => {
                    let mut label_buf = [0u8; CODE_LEN + 2];
                    let code = dref.code_str().as_bytes();
                    let clen = code.len().min(CODE_LEN);
                    label_buf[0] = b'<';
                    label_buf[1..1 + clen].copy_from_slice(&code[..clen]);
                    label_buf[1 + clen] = b'>';
                    if let Ok(text) = core::str::from_utf8(&label_buf[..clen + 2]) {
                        let s = Self::clip(text, max_chars);
                        canvas.draw_text(x + 24 + indent, ry + 3, s, ink, row_bg);
                    }
                }
            }
        }

        crate::scrollbar::draw_with_state(
            canvas,
            x + width.saturating_sub(15),
            top + 2,
            h.saturating_sub(188),
            self.start,
            self.total,
            rows,
            self.scroll.hover,
        );
        canvas.draw_text(x + 8, y + h - 72, crate::i18n::tr("< Trước"), ink, bg);
        canvas.draw_text(
            x + width.saturating_sub(62),
            y + h - 72,
            if self.error.is_some() {
                crate::i18n::tr("Lỗi đọc")
            } else if self.start + rows < self.total {
                crate::i18n::tr("Sau > *")
            } else {
                crate::i18n::tr("Sau >")
            },
            ink,
            bg,
        );
    }

    fn clip(text: &str, max_chars: usize) -> &str {
        let end = crate::text::cell_end(text, max_chars);
        &text[..end]
    }

    fn clip_computer<'a>(text: &str, max_chars: usize, out: &'a mut [u8; 40]) -> &'a str {
        if crate::text::cells(text).count() <= max_chars && text.len() <= out.len() {
            let n = crate::text::copy(text, out);
            return core::str::from_utf8(&out[..n]).unwrap_or("[?]");
        }
        let inner = text.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(text);
        let prefix = Self::clip(inner, max_chars.saturating_sub(5));
        let prefix = &prefix[..crate::text::prefix_len(prefix, out.len() - 5)];
        out[0] = b'[';
        out[1..1+prefix.len()].copy_from_slice(prefix.as_bytes());
        out[1+prefix.len()..5+prefix.len()].copy_from_slice(b"...]");
        core::str::from_utf8(&out[..5+prefix.len()]).unwrap_or("[?]")
    }
}
