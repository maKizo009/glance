use crate::arena::TreeArena;
use crate::model::{ArenaNode, ControlRole, NO_NODE, NodeSource, Rect};
use crate::search::strip_diacritics;
use compact_str::CompactString;
use rustc_hash::FxHashMap;

const CELL_SIZE: i32 = 64;

#[derive(Debug, Clone)]
pub struct OcrBox {
    pub text: CompactString,
    pub rect: Rect,
}

/// Summary of UIA structural coverage on a window, used to decide whether OCR is needed
/// and to surface actionable hints to the agent.
#[derive(Debug, Clone)]
pub struct CoverageReport {
    /// Approximate fraction `[0.0, 1.0]` of the window covered by meaningful UIA nodes.
    pub coverage_ratio: f32,
    pub meaningful_uia_nodes: usize,
    pub empty_document_detected: bool,
    pub holes: Vec<Rect>,
}

impl CoverageReport {
    pub fn hint(&self, ocr_ran: bool) -> Option<&'static str> {
        if ocr_ran {
            return None;
        }
        if self.empty_document_detected {
            return Some(
                "Empty browser/app Document in UIA tree; retry with source='ocr' or source='hybrid'",
            );
        }
        if self.meaningful_uia_nodes <= 5 || self.coverage_ratio < 0.20 {
            return Some(
                "Low UIA coverage (canvas/RDP/custom UI); retry with source='ocr' or source='hybrid'",
            );
        }
        None
    }
}

/// Uniform 64px spatial grid for fast O(1) average spatial lookup, hole detection, and OCR dedup.
#[derive(Debug, Default)]
pub struct SpatialGrid {
    cells: FxHashMap<(i32, i32), Vec<u32>>,
}

impl SpatialGrid {
    pub fn build(arena: &TreeArena) -> Self {
        let mut grid = Self::default();
        for (idx, node) in arena.nodes.iter().enumerate() {
            if node.source != NodeSource::Uia || node.rect.is_empty() {
                continue;
            }
            // Only index leaf/meaningful controls for dedup/coverage (not the outer Window container)
            if node.role == ControlRole::Window && node.first_child != NO_NODE {
                continue;
            }
            grid.insert(idx as u32, node.rect);
        }
        grid
    }

    pub fn insert(&mut self, node_idx: u32, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        let x0 = rect.x.div_euclid(CELL_SIZE);
        let y0 = rect.y.div_euclid(CELL_SIZE);
        let x1 = (rect.right() - 1).div_euclid(CELL_SIZE);
        let y1 = (rect.bottom() - 1).div_euclid(CELL_SIZE);
        // Guard against absurdly huge virtual coordinates
        if (x1 - x0) > 256 || (y1 - y0) > 256 {
            return;
        }
        for cy in y0..=y1 {
            for cx in x0..=x1 {
                self.cells.entry((cx, cy)).or_default().push(node_idx);
            }
        }
    }

    pub fn query_point<'a>(&self, arena: &'a TreeArena, x: i32, y: i32) -> Vec<&'a ArenaNode> {
        let key = (x.div_euclid(CELL_SIZE), y.div_euclid(CELL_SIZE));
        let Some(indices) = self.cells.get(&key) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &idx in indices {
            let n = &arena.nodes[idx as usize];
            if n.rect.contains_point(x, y) {
                out.push(n);
            }
        }
        out
    }

    /// Evaluates UIA coverage across the window, detecting empty browser `Document` surfaces
    /// (like WhatsApp Web PWA) and opaque regions (canvas, RDP, games) where selective OCR helps.
    pub fn analyze_coverage(&self, arena: &TreeArena, window_rect: Rect) -> CoverageReport {
        if window_rect.is_empty() {
            return CoverageReport {
                coverage_ratio: 0.0,
                meaningful_uia_nodes: 0,
                empty_document_detected: false,
                holes: Vec::new(),
            };
        }

        let win_area = window_rect.area();
        let mut meaningful_uia = 0usize;
        let mut empty_doc = false;
        let mut empty_doc_rects = Vec::new();
        let mut covered_cells: rustc_hash::FxHashSet<(i32, i32)> = rustc_hash::FxHashSet::default();

        for node in &arena.nodes {
            if node.source != NodeSource::Uia || node.role == ControlRole::Window {
                continue;
            }
            if node.role == ControlRole::Document && node.first_child == NO_NODE {
                let clipped = node.rect.intersection(window_rect);
                // Browser Document with no UIA children covering a significant area
                if clipped.area() * 4 >= win_area || clipped.area() >= 40_000 {
                    empty_doc = true;
                    empty_doc_rects.push(clipped);
                    continue;
                }
            }
            meaningful_uia += 1;

            // Count covered 64px grid cells for leaf/text/interactive elements (skipping huge wrapper panes)
            let clipped = node.rect.intersection(window_rect);
            if !clipped.is_empty() && clipped.area() * 2 < win_area {
                let x0 = clipped.x.div_euclid(CELL_SIZE);
                let y0 = clipped.y.div_euclid(CELL_SIZE);
                let x1 = (clipped.right() - 1).div_euclid(CELL_SIZE);
                let y1 = (clipped.bottom() - 1).div_euclid(CELL_SIZE);
                if (x1 - x0) <= 64 && (y1 - y0) <= 64 {
                    for cy in y0..=y1 {
                        for cx in x0..=x1 {
                            covered_cells.insert((cx, cy));
                        }
                    }
                }
            }
        }

        let total_cells = (((window_rect.w + CELL_SIZE - 1) / CELL_SIZE).max(1) as usize)
            * (((window_rect.h + CELL_SIZE - 1) / CELL_SIZE).max(1) as usize);
        let coverage_ratio = (covered_cells.len() as f32 / total_cells.max(1) as f32).min(1.0);

        let mut holes = if !empty_doc_rects.is_empty() {
            empty_doc_rects
        } else {
            self.detect_ocr_holes(arena, window_rect)
        };
        if empty_doc && holes.is_empty() {
            holes.push(window_rect);
        }

        CoverageReport {
            coverage_ratio,
            meaningful_uia_nodes: meaningful_uia,
            empty_document_detected: empty_doc,
            holes,
        }
    }

    /// Detects visual "holes" where UIA coverage is missing or sparse (canvas, RDP, games,
    /// custom-rendered views) and selective OCR should run.
    pub fn detect_ocr_holes(&self, arena: &TreeArena, window_rect: Rect) -> Vec<Rect> {
        if window_rect.is_empty() {
            return Vec::new();
        }
        let win_area = window_rect.area();
        if win_area < 16_000 {
            return Vec::new();
        }

        // Case 1: Tree is nearly empty (e.g., RDP, game, custom DirectX/OpenGL app)
        let meaningful_uia = arena
            .nodes
            .iter()
            .filter(|n| n.source == NodeSource::Uia && n.role != ControlRole::Window)
            .count();
        if meaningful_uia <= 3 {
            return vec![window_rect];
        }

        // If the window already exposes a rich UIA tree (e.g. modern browser/app with 20+ controls),
        // only run auto-OCR on explicitly opaque remote/canvas surfaces (RDP/VM/direct canvas),
        // avoiding unnecessary ~70ms WinRT OCR overhead on normal web pages.
        let rich_uia = meaningful_uia >= 20;

        // Case 2: Large leaf Pane / Custom / Document / Image nodes with no UIA children
        let mut holes = Vec::new();
        let min_hole_area = (win_area / 8).max(40_000);
        for node in &arena.nodes {
            if node.source != NodeSource::Uia || node.first_child != NO_NODE {
                continue;
            }
            let is_remote_or_canvas = node.class_name.contains("TscShellContainer")
                || node.class_name.contains("IHWindowClass")
                || node.class_name.contains("RenderWidgetHost");
            if rich_uia && !is_remote_or_canvas {
                continue;
            }
            let is_opaque_surface = is_remote_or_canvas
                || matches!(
                    node.role,
                    ControlRole::Pane | ControlRole::Custom | ControlRole::Document | ControlRole::Image
                );

            if !is_opaque_surface {
                continue;
            }
            // If it already exposes rich text via Name/Value, skip OCR
            if node.name.len() > 40 || node.value.as_ref().is_some_and(|v| v.len() > 40) {
                continue;
            }
            let clipped = node.rect.intersection(window_rect);
            if clipped.area() >= min_hole_area {
                holes.push(clipped);
            }
        }

        // Merge overlapping holes (cap to 4 regions so OCR stays fast)
        holes.sort_by_key(|r| std::cmp::Reverse(r.area()));
        let mut merged: Vec<Rect> = Vec::new();
        for h in holes {
            if merged.iter().any(|m| {
                let inter = m.intersection(h).area();
                inter * 2 >= h.area()
            }) {
                continue;
            }
            merged.push(h);
            if merged.len() >= 4 {
                break;
            }
        }
        merged
    }

    /// Filters out OCR boxes whose center lands inside a UIA node already containing the same text.
    pub fn dedup_ocr(&self, arena: &TreeArena, ocr_boxes: &[OcrBox]) -> Vec<(CompactString, Rect)> {
        let mut kept = Vec::with_capacity(ocr_boxes.len());
        for ob in ocr_boxes {
            let clean = ob.text.trim();
            if clean.is_empty() || ob.rect.is_empty() {
                continue;
            }
            let norm_ocr = strip_diacritics(clean).to_ascii_lowercase();
            if norm_ocr.is_empty() {
                continue;
            }
            let (cx, cy) = ob.rect.center();
            let hits = self.query_point(arena, cx, cy);
            let duplicated = hits.iter().any(|uia| {
                let norm_name = strip_diacritics(&uia.name).to_ascii_lowercase();
                if !norm_name.is_empty() && norm_name.contains(&norm_ocr) {
                    return true;
                }
                if let Some(ref val) = uia.value {
                    let norm_val = strip_diacritics(val).to_ascii_lowercase();
                    if !norm_val.is_empty() && norm_val.contains(&norm_ocr) {
                        return true;
                    }
                }
                false
            });
            if !duplicated {
                kept.push((CompactString::new(clean), ob.rect));
            }
        }
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{PruneOptions, StableIdRegistry};
    use crate::model::{PatternFlags, RawNode};

    #[test]
    fn dedups_ocr_text_already_present_in_uia() {
        let win = Rect::new(0, 0, 800, 600);
        let mut btn = RawNode::uia(Some(0), ControlRole::Button, "Configurações", Rect::new(50, 50, 140, 32));
        btn.patterns = PatternFlags::INVOKE;
        let raw = vec![RawNode::uia(None, ControlRole::Window, "App", win), btn];
        let mut reg = StableIdRegistry::new();
        let arena = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);
        let grid = SpatialGrid::build(&arena);

        let ocr = vec![
            OcrBox {
                text: CompactString::const_new("Configuracoes"),
                rect: Rect::new(60, 54, 100, 20),
            },
            OcrBox {
                text: CompactString::const_new("Botao Canvas"),
                rect: Rect::new(400, 300, 120, 24),
            },
        ];

        let kept = grid.dedup_ocr(&arena, &ocr);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0.as_str(), "Botao Canvas");
    }

    #[test]
    fn detects_empty_window_as_ocr_hole() {
        let win = Rect::new(0, 0, 1000, 700);
        let raw = vec![RawNode::uia(None, ControlRole::Window, "RDP", win)];
        let mut reg = StableIdRegistry::new();
        let arena = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);
        let grid = SpatialGrid::build(&arena);
        let holes = grid.detect_ocr_holes(&arena, win);
        assert_eq!(holes, vec![win]);
    }

    #[test]
    fn detects_empty_browser_document_in_coverage_report() {
        let win = Rect::new(0, 0, 1920, 1032);
        let mut btn = RawNode::uia(Some(0), ControlRole::Button, "Fechar", Rect::new(1870, 0, 45, 30));
        btn.patterns = PatternFlags::INVOKE;
        let doc = RawNode::uia(Some(0), ControlRole::Document, "", Rect::new(0, 32, 1920, 1000));
        let raw = vec![
            RawNode::uia(None, ControlRole::Window, "WhatsApp Web", win),
            btn,
            doc,
        ];
        let mut reg = StableIdRegistry::new();
        let arena = TreeArena::build_pruned(&raw, win, 1, PruneOptions::default(), &mut reg);
        let grid = SpatialGrid::build(&arena);
        let cov = grid.analyze_coverage(&arena, win);
        assert!(cov.empty_document_detected);
        assert!(!cov.holes.is_empty());
        assert!(cov.hint(false).unwrap().contains("Empty browser/app Document"));
        assert_eq!(cov.hint(true), None);
    }
}
