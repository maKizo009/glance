use crate::arena::TreeArena;
use crate::diff::TreeDiff;
use crate::model::{ArenaNode, NO_NODE, NodeId, NodeSource, NodeState, WindowInfo};

#[derive(Debug, Clone, Copy, Default)]
pub struct FormatOptions {
    pub include_coords: bool,
    pub include_automation_id: bool,
    /// Optional subtree root ID to render only a specific container (e.g. table or document).
    pub root_id: Option<NodeId>,
    /// Optional character budget cap so huge pages never overflow tool output silently.
    pub max_chars: Option<usize>,
}

/// Rough token count estimator (~4 chars per token for compact ASCII/Latin text).
#[inline]
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

pub fn format_windows(
    windows: &[WindowInfo],
    self_elevated: bool,
    policy_summary: &str,
    out: &mut String,
) {
    out.clear();
    out.push_str("# windows count=");
    push_usize(out, windows.len());
    out.push(' ');
    out.push_str(policy_summary);
    out.push('\n');

    for w in windows {
        out.push('[');
        out.push_str(&w.id);
        out.push_str("] ");
        out.push_str(&w.process_name);
        out.push_str(" \"");
        push_escaped(out, &w.title);
        out.push('"');
        if w.is_focused {
            out.push_str(" focus");
        }
        if w.is_minimized {
            out.push_str(" minimized");
        }
        if w.is_elevated {
            out.push_str(if self_elevated {
                " elevated"
            } else {
                " elevated(uipi-blocked)"
            });
        }
        if w.is_blocked {
            out.push_str(" BLOCKED");
            if let Some(ref reason) = w.block_reason {
                out.push_str("(\"");
                push_escaped(out, reason);
                out.push_str("\")");
            }
        }
        out.push_str(" (");
        push_i32(out, w.rect.w);
        out.push('x');
        push_i32(out, w.rect.h);
        out.push_str(")\n");
    }
}

pub fn format_snapshot(
    arena: &TreeArena,
    win_id: &str,
    win_title: &str,
    opts: FormatOptions,
    out: &mut String,
) {
    out.clear();
    out.push_str("win ");
    out.push_str(win_id);
    out.push_str(" \"");
    push_escaped(out, win_title);
    out.push_str("\" gen=");
    push_u64(out, arena.generation);
    out.push_str(" nodes=");
    push_usize(out, arena.nodes.len());
    if arena.truncated {
        out.push_str(" TRUNCATED");
    }
    out.push('\n');

    if arena.root == NO_NODE {
        out.push_str("(empty)\n");
        return;
    }

    let start_idx = match opts.root_id {
        Some(rid) => match arena.id_to_index.get(&rid) {
            Some(&idx) => idx,
            None => {
                out.push_str("(root_id not found in snapshot)\n");
                return;
            }
        },
        None => arena.root,
    };

    let char_cap = opts.max_chars.unwrap_or(usize::MAX);
    let mut emitted_nodes = 0usize;
    let mut truncated_by_chars = false;

    // Iterative pre-order with indentation depth
    let mut stack: Vec<(u32, u16)> = vec![(start_idx, 0)];
    while let Some((idx, depth)) = stack.pop() {
        let node = &arena.nodes[idx as usize];
        // Skip printing redundant root Window line if it has children (unless explicit root_id)
        if opts.root_id.is_some() || idx != arena.root || node.first_child == NO_NODE {
            if out.len() >= char_cap {
                truncated_by_chars = true;
                break;
            }
            for _ in 0..depth.saturating_sub(1).min(8) {
                out.push_str("  ");
            }
            format_node_line(node, opts, out);
            out.push('\n');
            emitted_nodes += 1;
        }

        // Collect children in reverse to preserve sibling order
        let mut kids = Vec::new();
        let mut c = node.first_child;
        while c != NO_NODE {
            kids.push(c);
            c = arena.nodes[c as usize].next_sibling;
        }
        for &kid in kids.iter().rev() {
            stack.push((kid, depth.saturating_add(1)));
        }
    }

    if truncated_by_chars {
        out.push_str("# output_capped_at=");
        push_usize(out, char_cap);
        out.push_str("chars emitted=");
        push_usize(out, emitted_nodes);
        out.push('/');
        push_usize(out, arena.nodes.len());
        out.push_str(" (use find, root_id, or higher max_chars to drill down)\n");
    }
}

pub fn format_diff(
    diff: &TreeDiff,
    curr: &TreeArena,
    prev_gen: u64,
    win_id: &str,
    opts: FormatOptions,
    out: &mut String,
) {
    out.clear();
    match diff {
        TreeDiff::Unchanged => {
            out.push_str("win ");
            out.push_str(win_id);
            out.push_str(" gen=");
            push_u64(out, curr.generation);
            out.push_str(" unchanged\n");
        }
        TreeDiff::Delta {
            added,
            removed,
            changed,
        } => {
            out.push_str("win ");
            out.push_str(win_id);
            out.push_str(" gen ");
            push_u64(out, prev_gen);
            out.push_str("->");
            push_u64(out, curr.generation);
            out.push_str(" +");
            push_usize(out, added.len());
            out.push_str(" -");
            push_usize(out, removed.len());
            out.push_str(" ~");
            push_usize(out, changed.len());
            out.push('\n');

            for &idx in added {
                out.push_str("+ ");
                format_node_line(&curr.nodes[idx as usize], opts, out);
                out.push('\n');
            }
            for ch in changed {
                out.push_str("~ [");
                ch.id.write_to(out);
                out.push(']');
                if let Some(ref name) = ch.name_changed {
                    out.push_str(" \"");
                    push_escaped(out, name);
                    out.push('"');
                }
                if let Some(ref val) = ch.value_changed {
                    out.push_str(" val=");
                    match val {
                        Some(v) => {
                            out.push('"');
                            push_escaped(out, v);
                            out.push('"');
                        }
                        None => out.push_str("null"),
                    }
                }
                if let Some(st) = ch.state_changed {
                    push_state_flags(st, out);
                }
                if let Some(omitted) = ch.omitted_changed {
                    out.push_str(" (+");
                    push_u32(out, omitted);
                    out.push_str(" omitted)");
                }
                out.push('\n');
            }
            if !removed.is_empty() {
                out.push_str("- ");
                for (i, id) in removed.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    id.write_to(out);
                }
                out.push('\n');
            }
        }
    }
}

pub fn format_node_line(node: &ArenaNode, opts: FormatOptions, out: &mut String) {
    out.push('[');
    node.id.write_to(out);
    out.push_str("] ");
    if node.source == NodeSource::Ocr {
        out.push_str("Ocr ");
    } else {
        out.push_str(node.role.as_str());
        out.push(' ');
    }
    if !node.name.is_empty() {
        out.push('"');
        push_escaped(out, &node.name);
        out.push('"');
    }
    if let Some(ref val) = node.value
        && !val.is_empty()
        && val.as_str() != node.name.as_str()
    {
        out.push_str(" val=\"");
        push_escaped(out, val);
        out.push('"');
    }
    if opts.include_automation_id && !node.automation_id.is_empty() {
        out.push_str(" aid=");
        out.push_str(&node.automation_id);
    }
    push_state_flags(node.state, out);
    if let Some(pct) = node.scroll_v_pct {
        out.push_str(" scroll=");
        push_u32(out, pct as u32);
        out.push('%');
    }
    if node.omitted_children > 0 {
        out.push_str(" (+");
        push_u32(out, node.omitted_children);
        out.push_str(" more)");
    }
    // Include coordinates when requested OR for OCR / non-pattern controls
    if opts.include_coords || node.source == NodeSource::Ocr {
        out.push_str(" @(");
        push_i32(out, node.rect.x);
        out.push(',');
        push_i32(out, node.rect.y);
        out.push(',');
        push_i32(out, node.rect.w);
        out.push(',');
        push_i32(out, node.rect.h);
        out.push(')');
    }
}

fn push_state_flags(state: NodeState, out: &mut String) {
    if !state.contains(NodeState::ENABLED) {
        out.push_str(" disabled");
    }
    if state.contains(NodeState::FOCUSED) {
        out.push_str(" focus");
    }
    if state.contains(NodeState::PASSWORD) {
        out.push_str(" password");
    }
    if state.contains(NodeState::CHECKED) {
        out.push_str(" checked");
    } else if state.contains(NodeState::INDETERMINATE) {
        out.push_str(" mixed");
    }
    if state.contains(NodeState::SELECTED) {
        out.push_str(" selected");
    }
    if state.contains(NodeState::EXPANDED) {
        out.push_str(" expanded");
    } else if state.contains(NodeState::COLLAPSED) {
        out.push_str(" collapsed");
    }
    if state.contains(NodeState::MODAL) {
        out.push_str(" modal");
    }
    if state.contains(NodeState::READONLY) {
        out.push_str(" readonly");
    }
}

fn push_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push(' '),
            c => out.push(c),
        }
    }
}

#[inline]
fn push_i32(out: &mut String, v: i32) {
    let mut b = itoa::Buffer::new();
    out.push_str(b.format(v));
}

#[inline]
fn push_u32(out: &mut String, v: u32) {
    let mut b = itoa::Buffer::new();
    out.push_str(b.format(v));
}

#[inline]
fn push_u64(out: &mut String, v: u64) {
    let mut b = itoa::Buffer::new();
    out.push_str(b.format(v));
}

#[inline]
fn push_usize(out: &mut String, v: usize) {
    let mut b = itoa::Buffer::new();
    out.push_str(b.format(v));
}
