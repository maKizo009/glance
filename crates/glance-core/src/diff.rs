use crate::arena::TreeArena;
use crate::model::{NodeId, NodeState};
use compact_str::CompactString;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeChange {
    pub id: NodeId,
    pub arena_idx: u32,
    pub name_changed: Option<CompactString>,
    pub value_changed: Option<Option<CompactString>>,
    pub state_changed: Option<NodeState>,
    pub omitted_changed: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeDiff {
    Unchanged,
    Delta {
        added: Vec<u32>,
        removed: Vec<NodeId>,
        changed: Vec<NodeChange>,
    },
}

/// Computes an O(1) Merkle-short-circuited, O(n) key-based diff between two snapshots.
pub fn compute_diff(prev: &TreeArena, curr: &TreeArena) -> TreeDiff {
    if prev.root_merkle == curr.root_merkle && prev.nodes.len() == curr.nodes.len() {
        return TreeDiff::Unchanged;
    }

    let mut added = Vec::new();
    let mut changed = Vec::new();

    for (curr_idx, c_node) in curr.nodes.iter().enumerate() {
        match prev.id_to_index.get(&c_node.id) {
            None => added.push(curr_idx as u32),
            Some(&prev_idx) => {
                let p_node = &prev.nodes[prev_idx as usize];
                if p_node.content_hash == c_node.content_hash {
                    continue;
                }
                let name_changed = if p_node.name != c_node.name {
                    Some(c_node.name.clone())
                } else {
                    None
                };
                let value_changed = if p_node.value != c_node.value {
                    Some(c_node.value.clone())
                } else {
                    None
                };
                let state_changed = if p_node.state != c_node.state {
                    Some(c_node.state)
                } else {
                    None
                };
                let omitted_changed = if p_node.omitted_children != c_node.omitted_children {
                    Some(c_node.omitted_children)
                } else {
                    None
                };

                if name_changed.is_some()
                    || value_changed.is_some()
                    || state_changed.is_some()
                    || omitted_changed.is_some()
                {
                    changed.push(NodeChange {
                        id: c_node.id,
                        arena_idx: curr_idx as u32,
                        name_changed,
                        value_changed,
                        state_changed,
                        omitted_changed,
                    });
                }
            }
        }
    }

    let mut removed = Vec::new();
    for p_node in &prev.nodes {
        if !curr.id_to_index.contains_key(&p_node.id) {
            removed.push(p_node.id);
        }
    }

    if added.is_empty() && removed.is_empty() && changed.is_empty() {
        TreeDiff::Unchanged
    } else {
        TreeDiff::Delta {
            added,
            removed,
            changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{PruneOptions, StableIdRegistry};
    use crate::model::{ControlRole, PatternFlags, RawNode, Rect};

    #[test]
    fn merkle_short_circuit_and_minimal_delta() {
        let win = Rect::new(0, 0, 800, 600);
        let mut edit = RawNode::uia(Some(0), ControlRole::Edit, "Editor", Rect::new(10, 40, 400, 200));
        edit.runtime_id = vec![1, 2];
        edit.patterns = PatternFlags::VALUE;
        edit.value = Some(CompactString::const_new("Olá"));

        let mut btn = RawNode::uia(Some(0), ControlRole::Button, "Salvar", Rect::new(10, 10, 80, 24));
        btn.runtime_id = vec![1, 3];
        btn.patterns = PatternFlags::INVOKE;

        let raw1 = vec![
            RawNode::uia(None, ControlRole::Window, "Bloco", win),
            btn.clone(),
            edit.clone(),
        ];

        let mut reg = StableIdRegistry::new();
        let a1 = TreeArena::build_pruned(&raw1, win, 1, PruneOptions::default(), &mut reg);
        let a1_same = TreeArena::build_pruned(&raw1, win, 2, PruneOptions::default(), &mut reg);
        assert_eq!(compute_diff(&a1, &a1_same), TreeDiff::Unchanged);

        // Now modify Edit value and add a Dialog button
        edit.value = Some(CompactString::const_new("Olá mundo!"));
        let mut ok_btn = RawNode::uia(Some(0), ControlRole::Button, "Confirmar", Rect::new(200, 200, 90, 30));
        ok_btn.runtime_id = vec![1, 9];
        ok_btn.patterns = PatternFlags::INVOKE;
        let raw2 = vec![
            RawNode::uia(None, ControlRole::Window, "Bloco", win),
            btn,
            edit,
            ok_btn,
        ];
        let a2 = TreeArena::build_pruned(&raw2, win, 3, PruneOptions::default(), &mut reg);
        match compute_diff(&a1, &a2) {
            TreeDiff::Delta {
                added,
                removed,
                changed,
            } => {
                assert_eq!(added.len(), 1);
                assert_eq!(removed.len(), 0);
                assert_eq!(changed.len(), 1);
                assert_eq!(
                    changed[0].value_changed,
                    Some(Some(CompactString::const_new("Olá mundo!")))
                );
            }
            TreeDiff::Unchanged => panic!("expected delta"),
        }
    }
}
