use crate::model::{
    ArenaNode, ControlRole, NO_NODE, NodeId, NodeSource, NodeState, PatternFlags, RawNode, Rect,
};
use compact_str::CompactString;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveMode {
    /// Interactive controls + meaningful text labels (default, minimal tokens).
    Interactive,
    /// All visible non-wrapper nodes (more structure).
    Full,
    /// Only nodes containing readable text/values.
    Text,
}

impl Default for ObserveMode {
    fn default() -> Self {
        Self::Interactive
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PruneOptions {
    pub mode: ObserveMode,
    pub max_nodes: usize,
    pub max_list_items: usize,
    pub max_text_chars: usize,
    /// When true, retains offscreen / below-the-fold UIA nodes (lets Chromium/Electron lists
    /// of 100+ items be read in a single snapshot without manual scrolling).
    pub include_offscreen: bool,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            mode: ObserveMode::Interactive,
            max_nodes: 1_500,
            max_list_items: 25,
            max_text_chars: 180,
            include_offscreen: false,
        }
    }
}

/// Persistent mapping from runtime/structural fingerprint -> stable short ID (`e1`, `e2`...).
#[derive(Debug, Default)]
pub struct StableIdRegistry {
    uia_map: FxHashMap<u64, u32>,
    next_uia: u32,
    ocr_map: FxHashMap<u64, u32>,
    next_ocr: u32,
}

impl StableIdRegistry {
    pub fn new() -> Self {
        Self {
            uia_map: FxHashMap::default(),
            next_uia: 1,
            ocr_map: FxHashMap::default(),
            next_ocr: 1,
        }
    }

    #[inline]
    pub fn resolve_uia(&mut self, runtime_key: u64) -> NodeId {
        let num = *self.uia_map.entry(runtime_key).or_insert_with(|| {
            let id = self.next_uia;
            self.next_uia = self.next_uia.saturating_add(1);
            id
        });
        NodeId::uia(num)
    }

    #[inline]
    pub fn resolve_ocr(&mut self, ocr_key: u64) -> NodeId {
        let num = *self.ocr_map.entry(ocr_key).or_insert_with(|| {
            let id = self.next_ocr;
            self.next_ocr = self.next_ocr.saturating_add(1);
            id
        });
        NodeId::ocr(num)
    }

    pub fn clear_if_oversized(&mut self, limit: usize) {
        if self.uia_map.len() > limit {
            self.uia_map.clear();
        }
        if self.ocr_map.len() > limit {
            self.ocr_map.clear();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeArena {
    pub generation: u64,
    pub window_rect: Rect,
    pub root: u32,
    pub root_merkle: u64,
    pub truncated: bool,
    pub raw_node_count: usize,
    pub nodes: Vec<ArenaNode>,
    #[serde(skip)]
    pub id_to_index: FxHashMap<NodeId, u32>,
}

impl TreeArena {
    pub fn empty(generation: u64, window_rect: Rect) -> Self {
        Self {
            generation,
            window_rect,
            root: NO_NODE,
            root_merkle: 0,
            truncated: false,
            raw_node_count: 0,
            nodes: Vec::new(),
            id_to_index: FxHashMap::default(),
        }
    }

    pub fn rebuild_index(&mut self) {
        self.id_to_index.clear();
        self.id_to_index.reserve(self.nodes.len());
        for (idx, n) in self.nodes.iter().enumerate() {
            self.id_to_index.insert(n.id, idx as u32);
        }
    }

    #[inline]
    pub fn get_by_id(&self, id: NodeId) -> Option<&ArenaNode> {
        let &idx = self.id_to_index.get(&id)?;
        self.nodes.get(idx as usize)
    }

    pub fn children(&self, idx: u32) -> ChildIter<'_> {
        let next = self
            .nodes
            .get(idx as usize)
            .map_or(NO_NODE, |n| n.first_child);
        ChildIter {
            nodes: &self.nodes,
            next,
        }
    }

    /// Appends OCR nodes as children of the root (or top-level if empty) and recomputes root Merkle.
    pub fn append_ocr_nodes(
        &mut self,
        ocr_items: &[(CompactString, Rect)],
        registry: &mut StableIdRegistry,
    ) -> usize {
        if ocr_items.is_empty() {
            return 0;
        }
        if self.root == NO_NODE {
            let root_id = registry.resolve_uia(xxh3_64(b"__synthetic_root__"));
            let root_node = ArenaNode {
                id: root_id,
                runtime_key: xxh3_64(b"__synthetic_root__"),
                parent: NO_NODE,
                first_child: NO_NODE,
                next_sibling: NO_NODE,
                role: ControlRole::Window,
                source: NodeSource::Uia,
                name: CompactString::const_new("Window"),
                automation_id: CompactString::default(),
                class_name: CompactString::default(),
                value: None,
                rect: self.window_rect,
                patterns: PatternFlags::NONE,
                state: NodeState::ENABLED,
                content_hash: 0,
                merkle_hash: 0,
                omitted_children: 0,
                scroll_v_pct: None,
            };
            self.nodes.push(root_node);
            self.root = 0;
            self.id_to_index.insert(root_id, 0);
        }

        let parent_idx = self.root;
        let mut last_child = self.nodes[parent_idx as usize].first_child;
        if last_child != NO_NODE {
            while self.nodes[last_child as usize].next_sibling != NO_NODE {
                last_child = self.nodes[last_child as usize].next_sibling;
            }
        }

        let mut added = 0usize;
        for (text, rect) in ocr_items {
            // Quantize coordinates to 8px grid for stability across minor jitter
            let key = compute_ocr_key(text, *rect);
            let id = registry.resolve_ocr(key);
            if self.id_to_index.contains_key(&id) {
                continue;
            }
            let mut node = ArenaNode {
                id,
                runtime_key: key,
                parent: parent_idx,
                first_child: NO_NODE,
                next_sibling: NO_NODE,
                role: ControlRole::Text,
                source: NodeSource::Ocr,
                name: text.clone(),
                automation_id: CompactString::default(),
                class_name: CompactString::default(),
                value: None,
                rect: *rect,
                patterns: PatternFlags::NONE,
                state: NodeState::ENABLED,
                content_hash: 0,
                merkle_hash: 0,
                omitted_children: 0,
                scroll_v_pct: None,
            };
            node.content_hash = compute_content_hash(&node);
            node.merkle_hash = node.content_hash;

            let new_idx = self.nodes.len() as u32;
            self.nodes.push(node);
            self.id_to_index.insert(id, new_idx);
            if last_child == NO_NODE {
                self.nodes[parent_idx as usize].first_child = new_idx;
            } else {
                self.nodes[last_child as usize].next_sibling = new_idx;
            }
            last_child = new_idx;
            added += 1;
        }

        if added > 0 {
            self.recompute_merkle();
        }
        added
    }

    pub fn recompute_merkle(&mut self) {
        if self.root == NO_NODE {
            self.root_merkle = 0;
            return;
        }
        // Post-order traversal without recursion (safe for very deep UIA trees)
        let mut stack: Vec<(u32, bool)> = Vec::with_capacity(self.nodes.len());
        stack.push((self.root, false));
        let mut scratch: Vec<u8> = Vec::with_capacity(128);

        while let Some((idx, visited)) = stack.pop() {
            if !visited {
                stack.push((idx, true));
                let mut child = self.nodes[idx as usize].first_child;
                while child != NO_NODE {
                    stack.push((child, false));
                    child = self.nodes[child as usize].next_sibling;
                }
            } else {
                let c_hash = compute_content_hash(&self.nodes[idx as usize]);
                self.nodes[idx as usize].content_hash = c_hash;
                scratch.clear();
                scratch.extend_from_slice(&c_hash.to_le_bytes());
                let mut child = self.nodes[idx as usize].first_child;
                while child != NO_NODE {
                    let child_m = self.nodes[child as usize].merkle_hash;
                    scratch.extend_from_slice(&child_m.to_le_bytes());
                    child = self.nodes[child as usize].next_sibling;
                }
                self.nodes[idx as usize].merkle_hash = xxh3_64(&scratch);
            }
        }
        self.root_merkle = self.nodes[self.root as usize].merkle_hash;
    }

    /// Builds a pruned, wrapper-collapsed, Merkle-hashed `TreeArena` from raw UIA nodes.
    pub fn build_pruned(
        raw: &[RawNode],
        window_rect: Rect,
        generation: u64,
        opts: PruneOptions,
        registry: &mut StableIdRegistry,
    ) -> Self {
        if raw.is_empty() {
            return Self::empty(generation, window_rect);
        }

        // 1. Build raw adjacency lists
        let n = raw.len();
        let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut root_raw: usize = 0;
        for (i, node) in raw.iter().enumerate() {
            if let Some(p) = node.parent {
                if p < n && p != i {
                    children_of[p].push(i);
                }
            } else {
                root_raw = i;
            }
        }

        // 2. Precompute structural ancestor hashes & per-node runtime keys (iterative pre-order)
        let mut ancestor_hash = vec![0u64; n];
        let mut runtime_keys = vec![0u64; n];
        let mut order: Vec<usize> = Vec::with_capacity(n);
        let mut stack: Vec<usize> = vec![root_raw];
        let mut sibling_disambig: FxHashMap<(usize, u64), u32> = FxHashMap::default();

        while let Some(i) = stack.pop() {
            order.push(i);
            let node = &raw[i];
            let p_hash = node.parent.map_or(0, |p| ancestor_hash[p]);
            let base_key = compute_runtime_key(node, p_hash);
            let parent_key = node.parent.unwrap_or(usize::MAX);
            let occ = sibling_disambig
                .entry((parent_key, base_key))
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let final_key = if *occ == 0 {
                base_key
            } else {
                let mut buf = [0u8; 12];
                buf[..8].copy_from_slice(&base_key.to_le_bytes());
                buf[8..12].copy_from_slice(&occ.to_le_bytes());
                xxh3_64(&buf)
            };
            runtime_keys[i] = final_key;
            ancestor_hash[i] = final_key;

            for &c in children_of[i].iter().rev() {
                stack.push(c);
            }
        }

        // 3. Adjacent Text -> unnamed interactive sibling label merge
        let mut merged_names: FxHashMap<usize, CompactString> = FxHashMap::default();
        let mut consumed_label: Vec<bool> = vec![false; n];
        for kids in &children_of {
            if kids.len() < 2 {
                continue;
            }
            for w in kids.windows(2) {
                let a = w[0];
                let b = w[1];
                if raw[a].role == ControlRole::Text
                    && !raw[a].name.trim().is_empty()
                    && raw[b].name.trim().is_empty()
                    && (raw[b].role.is_interactive_role() || raw[b].patterns.is_actionable())
                    && is_label_adjacent(raw[a].rect, raw[b].rect)
                {
                    merged_names.insert(b, raw[a].name.clone());
                    consumed_label[a] = true;
                }
            }
        }

        // 4. Visibility & pruning pass -> construct pruned arena iteratively
        let mut arena = TreeArena {
            generation,
            window_rect,
            root: NO_NODE,
            root_merkle: 0,
            truncated: false,
            raw_node_count: n,
            nodes: Vec::with_capacity(n.min(opts.max_nodes).max(16)),
            id_to_index: FxHashMap::default(),
        };

        // Determine which raw nodes should be kept vs collapsed vs dropped.
        // We compute `subtree_has_kept` bottom-up so empty subtrees are completely dropped!
        let mut is_visible = vec![false; n];
        let mut is_meaningful = vec![false; n];
        for &i in &order {
            let rn = &raw[i];
            if i == root_raw {
                is_visible[i] = true;
                is_meaningful[i] = true;
                continue;
            }
            if consumed_label[i] {
                continue;
            }
            if !opts.include_offscreen {
                if rn.state.contains(NodeState::OFFSCREEN) {
                    continue;
                }
                if rn.rect.is_empty() {
                    continue;
                }
                if !window_rect.is_empty() && !rn.rect.intersects(window_rect) {
                    continue;
                }
            }
            if rn.role == ControlRole::Separator || rn.role == ControlRole::Thumb {
                continue;
            }

            let name = merged_names.get(&i).unwrap_or(&rn.name);

            // Drop decorative unnamed Images (e.g. Chromium/Steam icons inside Buttons/Hyperlinks)
            if opts.mode == ObserveMode::Interactive
                && rn.role == ControlRole::Image
                && name.trim().is_empty()
                && children_of[i].is_empty()
            {
                continue;
            }

            // Drop redundant child Text/Image nodes whose text is already contained inside their
            // interactive parent's name (cuts Steam/Web list tokens roughly in half!).
            if opts.mode == ObserveMode::Interactive
                && matches!(rn.role, ControlRole::Text | ControlRole::Image)
                && children_of[i].is_empty()
                && !name.trim().is_empty()
                && let Some(p_idx) = rn.parent
            {
                let p = &raw[p_idx];
                if matches!(
                    p.role,
                    ControlRole::Hyperlink
                        | ControlRole::Button
                        | ControlRole::MenuItem
                        | ControlRole::TabItem
                        | ControlRole::DataItem
                        | ControlRole::ListItem
                ) && p.name.contains(name.trim())
                {
                    continue;
                }
            }

            is_visible[i] = true;

            let has_text = !name.trim().is_empty()
                || (!rn.state.contains(NodeState::PASSWORD)
                    && rn
                        .value
                        .as_deref()
                        .is_some_and(|v| !v.trim().is_empty()));
            let interactive = if rn.role.is_wrapper_container() {
                rn.patterns.has_semantic_action()
            } else if rn.role == ControlRole::Image {
                !name.trim().is_empty()
            } else {
                rn.patterns.has_semantic_action()
                    || rn.role.is_interactive_role()
                    || rn.state.contains(NodeState::FOCUSABLE)
            };

            is_meaningful[i] = match opts.mode {
                ObserveMode::Interactive => {
                    interactive
                        || (has_text && !rn.role.is_wrapper_container())
                        || rn.role == ControlRole::Window
                        || rn.role.is_list_like()
                }
                ObserveMode::Full => !rn.role.is_wrapper_container() || has_text || interactive,
                ObserveMode::Text => has_text || rn.role == ControlRole::Window,
            };
        }

        let mut subtree_has_meaningful = is_meaningful.clone();
        for &i in order.iter().rev() {
            if let Some(p) = raw[i].parent
                && is_visible[i]
                && subtree_has_meaningful[i]
            {
                subtree_has_meaningful[p] = true;
            }
        }

        // Emit nodes in pre-order while collapsing useless wrapper containers and capping huge lists
        struct EmitFrame {
            raw_idx: usize,
            arena_parent: u32,
        }
        let mut emit_stack: Vec<EmitFrame> = vec![EmitFrame {
            raw_idx: root_raw,
            arena_parent: NO_NODE,
        }];
        let mut last_child_of: Vec<u32> = Vec::with_capacity(opts.max_nodes.min(n).max(16));

        while let Some(frame) = emit_stack.pop() {
            let i = frame.raw_idx;
            if !is_visible[i] || !subtree_has_meaningful[i] {
                continue;
            }

            let rn = &raw[i];
            let visible_kids: Vec<usize> = children_of[i]
                .iter()
                .copied()
                .filter(|&c| is_visible[c] && subtree_has_meaningful[c])
                .collect();

            // Wrapper collapsing: unnamed Pane/Group/Custom without semantic patterns simply
            // promotes children (ignores Chromium's ubiquitous LegacyIAccessiblePattern on divs).
            let can_collapse = i != root_raw
                && rn.role.is_wrapper_container()
                && !rn.patterns.has_semantic_action()
                && merged_names.get(&i).unwrap_or(&rn.name).trim().is_empty()
                && !rn.state.contains(NodeState::FOCUSED);

            if can_collapse {
                for &c in visible_kids.iter().rev() {
                    emit_stack.push(EmitFrame {
                        raw_idx: c,
                        arena_parent: frame.arena_parent,
                    });
                }
                continue;
            }

            if !is_meaningful[i] && visible_kids.is_empty() {
                continue;
            }

            if arena.nodes.len() >= opts.max_nodes {
                arena.truncated = true;
                break;
            }

            // Defense-in-depth: never store password values
            let sanitized_value = if rn.state.contains(NodeState::PASSWORD) {
                None
            } else {
                rn.value
                    .as_deref()
                    .map(|v| truncate_compact(v, opts.max_text_chars))
            };
            let raw_name = merged_names.get(&i).unwrap_or(&rn.name);
            let sanitized_name = truncate_compact(raw_name, opts.max_text_chars);

            let id = match rn.source {
                NodeSource::Uia => registry.resolve_uia(runtime_keys[i]),
                NodeSource::Ocr => registry.resolve_ocr(runtime_keys[i]),
            };

            // Cap massive homogeneous lists
            let mut omitted_children = 0u32;
            let kids_to_emit: &[usize] = if rn.role.is_list_like()
                && visible_kids.len() > opts.max_list_items
            {
                omitted_children = (visible_kids.len() - opts.max_list_items) as u32;
                &visible_kids[..opts.max_list_items]
            } else {
                &visible_kids[..]
            };

            let arena_idx = arena.nodes.len() as u32;
            arena.nodes.push(ArenaNode {
                id,
                runtime_key: runtime_keys[i],
                parent: frame.arena_parent,
                first_child: NO_NODE,
                next_sibling: NO_NODE,
                role: rn.role,
                source: rn.source,
                name: sanitized_name,
                automation_id: rn.automation_id.clone(),
                class_name: rn.class_name.clone(),
                value: sanitized_value,
                rect: rn.rect,
                patterns: rn.patterns,
                state: rn.state,
                content_hash: 0,
                merkle_hash: 0,
                omitted_children,
                scroll_v_pct: rn.scroll_v_pct,
            });
            last_child_of.push(NO_NODE);
            arena.id_to_index.insert(id, arena_idx);

            if frame.arena_parent == NO_NODE {
                arena.root = arena_idx;
            } else {
                let p = frame.arena_parent as usize;
                if arena.nodes[p].first_child == NO_NODE {
                    arena.nodes[p].first_child = arena_idx;
                } else {
                    let prev_sib = last_child_of[p];
                    arena.nodes[prev_sib as usize].next_sibling = arena_idx;
                }
                last_child_of[p] = arena_idx;
            }

            for &c in kids_to_emit.iter().rev() {
                emit_stack.push(EmitFrame {
                    raw_idx: c,
                    arena_parent: arena_idx,
                });
            }
        }

        arena.recompute_merkle();
        arena
    }
}

pub struct ChildIter<'a> {
    nodes: &'a [ArenaNode],
    next: u32,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.next == NO_NODE {
            None
        } else {
            let cur = self.next;
            self.next = self.nodes[cur as usize].next_sibling;
            Some(cur)
        }
    }
}

fn is_label_adjacent(label: Rect, target: Rect) -> bool {
    if label.is_empty() || target.is_empty() {
        return false;
    }
    // Same row: label just to the left of target
    let same_row = (label.y - target.y).abs() <= 24
        && target.x >= label.right() - 4
        && (target.x - label.right()) <= 48;
    // Stacked: label directly above target
    let above = (label.x - target.x).abs() <= 24
        && target.y >= label.bottom() - 4
        && (target.y - label.bottom()) <= 28;
    same_row || above
}

fn truncate_compact(s: &str, max_chars: usize) -> CompactString {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return CompactString::new(trimmed);
    }
    let mut out = String::with_capacity(max_chars + 24);
    for ch in trimmed.chars().take(max_chars) {
        out.push(ch);
    }
    let rem = count - max_chars;
    out.push_str("…(+");
    let mut buf = itoa::Buffer::new();
    out.push_str(buf.format(rem));
    out.push_str(" chars)");
    CompactString::from(out)
}

fn compute_runtime_key(node: &RawNode, parent_hash: u64) -> u64 {
    let mut buf = Vec::with_capacity(64);
    if !node.runtime_id.is_empty() {
        buf.push(0x01);
        for &v in &node.runtime_id {
            buf.extend_from_slice(&v.to_le_bytes());
        }
    } else {
        buf.push(0x02);
        buf.extend_from_slice(&parent_hash.to_le_bytes());
        buf.push(node.role as u8);
        buf.extend_from_slice(node.automation_id.as_bytes());
        buf.push(0x1f);
        buf.extend_from_slice(node.name.as_bytes());
        buf.push(0x1f);
        buf.extend_from_slice(node.class_name.as_bytes());
    }
    xxh3_64(&buf)
}

fn compute_ocr_key(text: &str, rect: Rect) -> u64 {
    let mut buf = Vec::with_capacity(text.len() + 16);
    buf.push(0x03);
    buf.extend_from_slice(&((rect.x / 8) as i32).to_le_bytes());
    buf.extend_from_slice(&((rect.y / 8) as i32).to_le_bytes());
    buf.extend_from_slice(text.as_bytes());
    xxh3_64(&buf)
}

pub(crate) fn compute_content_hash(node: &ArenaNode) -> u64 {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&node.id.num.to_le_bytes());
    buf.push(node.id.source as u8);
    buf.push(node.role as u8);
    buf.extend_from_slice(&node.state.0.to_le_bytes());
    buf.extend_from_slice(&node.patterns.0.to_le_bytes());
    buf.extend_from_slice(&node.omitted_children.to_le_bytes());
    buf.extend_from_slice(node.name.as_bytes());
    buf.push(0x1f);
    if let Some(ref v) = node.value {
        buf.extend_from_slice(v.as_bytes());
    }
    xxh3_64(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_wrappers_merges_labels_masks_passwords_and_caps_lists() {
        let win = Rect::new(0, 0, 1280, 720);
        let mut raw = Vec::new();
        // 0: Window
        raw.push(RawNode::uia(None, ControlRole::Window, "App", win));
        // 1: Unnamed wrapper Pane -> should collapse
        raw.push(RawNode::uia(Some(0), ControlRole::Pane, "", Rect::new(0, 0, 800, 600)));
        // 2: Text label next to unnamed Edit
        raw.push(RawNode::uia(Some(1), ControlRole::Text, "Usuário", Rect::new(20, 40, 80, 24)));
        // 3: Unnamed Edit -> gets label "Usuário"
        let mut edit = RawNode::uia(Some(1), ControlRole::Edit, "", Rect::new(110, 40, 200, 24));
        edit.patterns = PatternFlags::VALUE;
        edit.value = Some(CompactString::const_new("lucas"));
        raw.push(edit);
        // 4: Password Edit -> value MUST be stripped
        let mut pwd = RawNode::uia(Some(1), ControlRole::Edit, "Senha", Rect::new(110, 80, 200, 24));
        pwd.patterns = PatternFlags::VALUE;
        pwd.state = NodeState::ENABLED.union(NodeState::PASSWORD);
        pwd.value = Some(CompactString::const_new("super-secret"));
        raw.push(pwd);
        // 5: Offscreen button -> must be dropped
        let mut off = RawNode::uia(Some(1), ControlRole::Button, "Oculto", Rect::new(10, 10, 50, 20));
        off.state = NodeState::ENABLED.union(NodeState::OFFSCREEN);
        raw.push(off);
        // 6: List with 40 items -> capped to 25, omitted_children = 15
        raw.push(RawNode::uia(Some(0), ControlRole::List, "Arquivos", Rect::new(10, 120, 400, 500)));
        for i in 0..40 {
            let mut item = RawNode::uia(
                Some(6),
                ControlRole::ListItem,
                format!("Item {i}"),
                Rect::new(10, 130 + i * 10, 380, 10),
            );
            item.patterns = PatternFlags::SELECTION_ITEM;
            raw.push(item);
        }

        let mut reg = StableIdRegistry::new();
        let arena = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);

        assert!(!arena.nodes.iter().any(|n| n.role == ControlRole::Pane));
        assert!(!arena.nodes.iter().any(|n| n.name == "Oculto"));

        let user_edit = arena
            .nodes
            .iter()
            .find(|n| n.role == ControlRole::Edit && n.name == "Usuário")
            .expect("label should merge into unnamed edit");
        assert_eq!(user_edit.value.as_deref(), Some("lucas"));

        let pwd_node = arena
            .nodes
            .iter()
            .find(|n| n.name == "Senha")
            .expect("password node kept");
        assert_eq!(pwd_node.value, None, "password value must NEVER be exposed");

        let list = arena
            .nodes
            .iter()
            .find(|n| n.role == ControlRole::List)
            .expect("list kept");
        assert_eq!(list.omitted_children, 15);
    }

    #[test]
    fn stable_ids_persist_across_rebuilds() {
        let win = Rect::new(0, 0, 800, 600);
        let mut btn = RawNode::uia(Some(0), ControlRole::Button, "Salvar", Rect::new(10, 10, 80, 30));
        btn.runtime_id = vec![42, 1001];
        btn.patterns = PatternFlags::INVOKE;
        let raw = vec![RawNode::uia(None, ControlRole::Window, "Win", win), btn];

        let mut reg = StableIdRegistry::new();
        let a1 = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);
        let a2 = TreeArena::build_pruned(&raw, win, 2, PruneOptions::default(), &mut reg);

        let id1 = a1.nodes.iter().find(|n| n.name == "Salvar").unwrap().id;
        let id2 = a2.nodes.iter().find(|n| n.name == "Salvar").unwrap().id;
        assert_eq!(id1, id2);
        assert_eq!(a1.root_merkle, a2.root_merkle);
    }
}
